//! The write permissions a patch needs.

use std::collections::BTreeSet;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::apply_granted_turn_permissions;
use codex_apply_patch::ApplyPatchAction;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::models::PermissionProfile;
use codex_sandboxing::policy_transforms::effective_file_system_sandbox_policy;
use codex_sandboxing::policy_transforms::merge_uri_permission_profiles;
use codex_sandboxing::policy_transforms::normalize_additional_permissions;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;

pub(in crate::tools::handlers) fn file_paths_for_action(action: &ApplyPatchAction) -> Vec<PathUri> {
    action.mutation_endpoints().flat_map(|(path, endpoint)| {
        std::iter::once(path.clone()).chain((path != endpoint).then(|| endpoint.clone()))
    }).collect()
}

fn write_permissions_for_paths(
    file_paths: &[AbsolutePathBuf],
    file_system_sandbox_policy: &codex_protocol::permissions::FileSystemSandboxPolicy,
    cwd: &AbsolutePathBuf,
) -> Option<AdditionalPermissionProfile> {
    let write_access = file_system_sandbox_policy.prepare_access_with_cwd(cwd.as_path());
    let write_paths = file_paths
        .iter()
        .map(|path| {
            path.parent()
                .unwrap_or_else(|| path.clone())
                .into_path_buf()
        })
        .filter(|path| !write_access.can_write_path(path.as_path()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(AbsolutePathBuf::from_absolute_path)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;

    let permissions = (!write_paths.is_empty()).then_some(AdditionalPermissionProfile {
        file_system: Some(FileSystemPermissions::from_read_write_roots(
            Some(vec![]),
            Some(write_paths),
        )),
        ..Default::default()
    })?;

    normalize_additional_permissions(permissions).ok()
}

pub(in crate::tools::handlers) async fn effective_patch_permissions(
    session: &Session,
    turn: &TurnContext,
    approval_scope_id: &str,
    action: &ApplyPatchAction,
    cwd: &PathUri,
) -> std::io::Result<(
    Vec<PathUri>,
    crate::tools::handlers::EffectiveAdditionalPermissions,
    codex_protocol::permissions::FileSystemSandboxPolicy,
)> {
    let file_paths = file_paths_for_action(action);
    let native_cwd = match cwd.to_abs_path() {
        Ok(native_cwd) => native_cwd,
        Err(error) => {
            return external_patch_permissions(turn, file_paths).ok_or(error);
        }
    };
    let granted_permissions = merge_uri_permission_profiles(
        session
            .granted_session_permissions(approval_scope_id)
            .await
            .as_ref(),
        session
            .granted_turn_permissions(approval_scope_id)
            .await
            .as_ref(),
    );
    let granted_permissions = granted_permissions
        .map(AdditionalPermissionProfile::try_from)
        .transpose()?;
    let base_file_system_sandbox_policy = turn.file_system_sandbox_policy();
    let file_system_sandbox_policy = effective_file_system_sandbox_policy(
        &base_file_system_sandbox_policy,
        granted_permissions.as_ref(),
    );
    let native_file_paths = match file_paths
        .iter()
        .map(PathUri::to_abs_path)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(native_file_paths) => native_file_paths,
        Err(error) => {
            return external_patch_permissions(turn, file_paths).ok_or(error);
        }
    };
    let effective_additional_permissions = apply_granted_turn_permissions(
        session,
        approval_scope_id,
        native_cwd.as_path(),
        codex_protocol::models::SandboxPermissions::UseDefault,
        write_permissions_for_paths(&native_file_paths, &file_system_sandbox_policy, &native_cwd),
    )
    .await;

    Ok((
        file_paths,
        effective_additional_permissions,
        file_system_sandbox_policy,
    ))
}

fn external_patch_permissions(
    turn: &TurnContext,
    file_paths: Vec<PathUri>,
) -> Option<(
    Vec<PathUri>,
    crate::tools::handlers::EffectiveAdditionalPermissions,
    codex_protocol::permissions::FileSystemSandboxPolicy,
)> {
    matches!(
        turn.permission_profile(),
        PermissionProfile::External { .. }
    )
    .then(|| {
        (
            file_paths,
            crate::tools::handlers::EffectiveAdditionalPermissions {
                sandbox_permissions: codex_protocol::models::SandboxPermissions::UseDefault,
                additional_permissions_uri: None,
                permissions_preapproved: false,
            },
            codex_protocol::permissions::FileSystemSandboxPolicy::external_sandbox(),
        )
    })
}
