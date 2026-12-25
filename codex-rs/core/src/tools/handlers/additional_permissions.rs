//! Owns whether a call's extra sandbox permissions are allowed or already granted.

use std::path::Path;

use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile;
use codex_sandboxing::policy_transforms::intersect_uri_permission_profiles;
use codex_sandboxing::policy_transforms::merge_uri_permission_profiles;
use codex_sandboxing::policy_transforms::normalize_additional_permissions;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;

use crate::FunctionCallError;
use codex_protocol::models::SandboxPermissions;
use crate::session::session::Session;
use super::refusals::command_argument_refusal;
use super::refusals::command_permission_refusal;

const ADDITIONAL_PERMISSIONS_MISSING: &str =
    "missing `additional_permissions`; provide at least one of `network` or `file_system` when using `with_additional_permissions`";

fn escalation_not_allowed(approval_policy: impl std::fmt::Debug) -> String {
    format!(
        "approval policy is {approval_policy:?}; reject command — you cannot ask for escalated permissions if the approval policy is {approval_policy:?}"
    )
}

/// Whether a fresh inline sandbox override may reach its approval flow.
/// Untrusted mode still classifies ordinary commands itself; it does not accept
/// model-requested sandbox overrides. Preapproved grants bypass this check.
pub(crate) fn allows_inline_sandbox_approval(policy: AskForApproval) -> bool {
    match policy {
        AskForApproval::OnRequest => true,
        AskForApproval::Granular(config) => config.allows_sandbox_approval(),
        AskForApproval::UnlessTrusted | AskForApproval::Never => false,
    }
}

/// Whether this call may ask for a sandbox override that nothing granted yet.
pub(in crate::tools) fn check_sandbox_override_allowed(
    approval_policy: AskForApproval,
    permissions: &EffectiveAdditionalPermissions,
) -> Result<(), FunctionCallError> {
    if permissions.sandbox_permissions.requests_sandbox_override()
        && !permissions.permissions_preapproved
        && !allows_inline_sandbox_approval(approval_policy)
    {
        return Err(command_permission_refusal(escalation_not_allowed(approval_policy)));
    }
    Ok(())
}

/// Permission URI paths must convert to native paths before normalization.
pub(in crate::tools) fn normalize_and_validate_additional_permissions_uri(
    sandbox_permissions: SandboxPermissions,
    additional_permissions: Option<UriAdditionalPermissionProfile>,
) -> Result<Option<UriAdditionalPermissionProfile>, FunctionCallError> {
    normalize_and_validate_permission_profile(
        sandbox_permissions,
        additional_permissions,
        |permissions| {
            let native = AdditionalPermissionProfile::try_from(permissions)
                .map_err(|error| error.to_string())?;
            normalize_additional_permissions(native).map(Into::into)
        },
        UriAdditionalPermissionProfile::is_empty,
    )
}

fn normalize_and_validate_permission_profile<T>(
    sandbox_permissions: SandboxPermissions,
    additional_permissions: Option<T>,
    normalize: fn(T) -> Result<T, String>,
    is_empty: fn(&T) -> bool,
) -> Result<Option<T>, FunctionCallError> {
    let uses_additional_permissions = matches!(
        sandbox_permissions,
        SandboxPermissions::WithAdditionalPermissions
    );

    if uses_additional_permissions {
        let Some(additional_permissions) = additional_permissions else {
            return Err(command_argument_refusal(ADDITIONAL_PERMISSIONS_MISSING.to_string()));
        };
        let normalized = normalize(additional_permissions).map_err(command_argument_refusal)?;
        if is_empty(&normalized) {
            return Err(command_argument_refusal(
                "`additional_permissions` must include at least one requested permission in `network` or `file_system`"
                    .to_string(),
            ));
        }
        return Ok(Some(normalized));
    }

    if additional_permissions.is_some() {
        Err(command_argument_refusal(
            "`additional_permissions` requires `sandbox_permissions` set to `with_additional_permissions`"
                .to_string(),
        ))
    } else {
        Ok(None)
    }
}

pub(in crate::tools) struct EffectiveAdditionalPermissions {
    pub sandbox_permissions: SandboxPermissions,
    pub additional_permissions_uri: Option<UriAdditionalPermissionProfile>,
    pub permissions_preapproved: bool,
}

pub(in crate::tools) async fn apply_granted_turn_permissions(
    session: &Session,
    approval_scope_id: &str,
    cwd: &Path,
    sandbox_permissions: SandboxPermissions,
    additional_permissions: Option<AdditionalPermissionProfile>,
) -> EffectiveAdditionalPermissions {
    let Ok(cwd) = AbsolutePathBuf::from_absolute_path(cwd) else {
        unreachable!("permission matching cwd must be absolute");
    };
    apply_granted_turn_permissions_uri(
        session,
        approval_scope_id,
        &PathUri::from_abs_path(&cwd),
        sandbox_permissions,
        additional_permissions,
    )
    .await
}

pub(in crate::tools) async fn apply_granted_turn_permissions_uri(
    session: &Session,
    approval_scope_id: &str,
    cwd: &PathUri,
    sandbox_permissions: SandboxPermissions,
    additional_permissions: Option<AdditionalPermissionProfile>,
) -> EffectiveAdditionalPermissions {
    if matches!(sandbox_permissions, SandboxPermissions::RequireEscalated) {
        return EffectiveAdditionalPermissions {
            sandbox_permissions,
            additional_permissions_uri: additional_permissions.map(Into::into),
            permissions_preapproved: false,
        };
    }

    let granted_session_permissions = session.granted_session_permissions(approval_scope_id).await;
    let granted_turn_permissions = session.granted_turn_permissions(approval_scope_id).await;
    let granted_permissions = merge_uri_permission_profiles(
        granted_session_permissions.as_ref(),
        granted_turn_permissions.as_ref(),
    );
    let requested_permissions_uri = additional_permissions.clone().map(Into::into);
    let effective_permissions_uri = merge_uri_permission_profiles(
        requested_permissions_uri.as_ref(),
        granted_permissions.as_ref(),
    );
    let permissions_preapproved = match (effective_permissions_uri.as_ref(), granted_permissions) {
        (Some(effective_permissions), Some(granted_permissions)) => {
            uri_permissions_are_preapproved(effective_permissions, granted_permissions, cwd)
        }
        _ => false,
    };

    let sandbox_permissions = if effective_permissions_uri.is_some()
        && !sandbox_permissions.uses_additional_permissions()
    {
        SandboxPermissions::WithAdditionalPermissions
    } else {
        sandbox_permissions
    };

    EffectiveAdditionalPermissions {
        sandbox_permissions,
        additional_permissions_uri: effective_permissions_uri,
        permissions_preapproved,
    }
}

fn uri_permissions_are_preapproved(
    effective_permissions: &UriAdditionalPermissionProfile,
    granted_permissions: UriAdditionalPermissionProfile,
    cwd: &PathUri,
) -> bool {
    use codex_protocol::permissions::FileSystemAccessMode;
    use codex_protocol::permissions::FileSystemPath;

    let mut effective_permissions = effective_permissions.clone();
    let mut granted_permissions = granted_permissions;
    // A deny glob carried by the grant reaches the effective profile unchanged and narrows both
    // sides equally. Compare without it: the intersection rejects every path while the request
    // side holds a glob, so a glob of the request's own still fails the comparison below.
    if let (Some(effective), Some(granted)) = (
        effective_permissions.file_system.as_mut(),
        granted_permissions.file_system.as_mut(),
    ) {
        let shared = granted
            .entries
            .iter()
            .filter(|entry| {
                entry.access == FileSystemAccessMode::Deny
                    && matches!(entry.path, FileSystemPath::GlobPattern { .. })
                    && effective.entries.contains(entry)
            })
            .cloned()
            .collect::<Vec<_>>();
        effective.entries.retain(|entry| !shared.contains(entry));
        granted.entries.retain(|entry| !shared.contains(entry));
    }
    // A stored grant is already bound to the cwd. Bind the effective profile the same way, with
    // its own denies kept off the request side so that they cannot reject its entries here.
    let mut allowed_permissions = effective_permissions.clone();
    if let Some(allowed) = allowed_permissions.file_system.as_mut() {
        allowed
            .entries
            .retain(|entry| entry.access != FileSystemAccessMode::Deny);
    }
    let materialized_effective_permissions =
        intersect_uri_permission_profiles(allowed_permissions, effective_permissions.clone(), cwd);
    intersect_uri_permission_profiles(effective_permissions, granted_permissions, cwd)
        == materialized_effective_permissions
}
