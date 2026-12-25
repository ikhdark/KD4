//! Owns whether managed policy plus this backend allow a permission profile.

use std::collections::BTreeMap;

use codex_config::ConfigLayerStack;
use codex_protocol::models::PermissionProfile;

use crate::config::ConstraintError;
use crate::config::ConstraintResult;

pub(in crate::config) fn check_managed_profile_id(
    allowed_profiles: Option<&BTreeMap<String, bool>>,
    profile_id: Option<&str>,
) -> ConstraintResult<()> {
    if let Some(allowed) = allowed_profiles
        && !profile_id.is_some_and(|id| allowed.get(id) == Some(&true))
    {
        let id = profile_id.unwrap_or("<unnamed>");
        return Err(ConstraintError::UpdateRejected {
            reason: format!("permission profile `{id}` is disallowed by requirements: allowed_permission_profiles"),
        });
    }
    Ok(())
}

pub(in crate::config) fn ensure_backend_supports_profile(
    profile: &PermissionProfile,
    profile_id: Option<&str>,
) -> ConstraintResult<()> {
    // A dedicated retrieval process has no general-purpose execution tools.
    // Its immutable scope cannot be expanded by a subsequent config update.
    if let Some(fixture) = codex_sandboxing::retrieval_fixture() {
        return if fixture.honors(profile) {
            Ok(())
        } else {
            Err(ConstraintError::UpdateRejected {
                reason: "permission profile differs from the bound retrieval fixture".to_string(),
            })
        };
    }
    if !codex_sandboxing::supports_permission_profile(profile) {
        let id = profile_id.unwrap_or("<unnamed>");
        return Err(ConstraintError::UpdateRejected {
            reason: format!("cannot enforce permission profile `{id}`: KD4's Windows execution backend runs with full filesystem and network access"),
        });
    }
    Ok(())
}

pub(in crate::config) fn permission_profile_is_available(
    config_layer_stack: &ConfigLayerStack,
    profile_id: &str,
    profile: &PermissionProfile,
) -> bool {
    check_managed_profile_id(
        config_layer_stack.requirements_toml().allowed_permission_profiles.as_ref(),
        Some(profile_id),
    )
    .and_then(|()| ensure_backend_supports_profile(profile, Some(profile_id)))
    .and_then(|()| config_layer_stack.requirements().permission_profile.can_set(profile))
    .is_ok()
}
