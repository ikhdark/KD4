//! Owns whether managed policy plus this backend allow a permission profile.

use std::collections::BTreeMap;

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

pub(in crate::config) fn admit_permission_profile(
    allowed_profiles: Option<&BTreeMap<String, bool>>,
    profile_id: Option<&str>,
    profile: &PermissionProfile,
) -> ConstraintResult<()> {
    check_managed_profile_id(allowed_profiles, profile_id)?;
    match profile {
        PermissionProfile::Disabled => Ok(()),
        PermissionProfile::Unsupported => {
            let id = profile_id.unwrap_or("<unnamed>");
            Err(ConstraintError::UpdateRejected {
                reason: format!("cannot enforce permission profile `{id}`: KD4's Windows execution backend runs with full filesystem and network access"),
            })
        }
    }
}

/// Refuses profiles that a settings file defines. Nothing here can enforce one,
/// and starting without it would drop a restriction the user asked for.
pub(in crate::config) fn refuse_defined_profiles(
    permissions: Option<&toml::Table>,
) -> std::io::Result<()> {
    let Some(id) = permissions.and_then(|profiles| profiles.keys().next()) else {
        return Ok(());
    };
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("cannot enforce permission profile `[permissions.{id}]`: KD4's Windows execution backend runs with full filesystem and network access; remove it from the configuration"),
    ))
}
