//! Owns choosing the permission profile a configuration starts with.

use std::io::ErrorKind;

use codex_config::ConfigRequirementsToml;
use codex_config::config_toml::ConfigToml;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use codex_protocol::models::PermissionProfile;

use crate::config::permission_admission::admit_permission_profile;
use crate::config::permission_admission::check_managed_profile_id;
use crate::config::permissions::builtin_permission_profile;

pub(in crate::config) struct DefaultPermissions<'a> {
    pub(in crate::config) profile_id: &'a str,
    pub(in crate::config) permission_profile: PermissionProfile,
    /// Whether an override, the configuration or the requirements named the
    /// profile. False when it is only the built-in fallback.
    pub(in crate::config) selected: bool,
}

pub(in crate::config) fn resolve_default_permissions<'a>(
    default_permissions_override: Option<&'a str>,
    configured_default_permissions: Option<&'a str>,
    requirements_toml: &'a ConfigRequirementsToml,
    startup_warnings: &mut Vec<String>,
) -> std::io::Result<DefaultPermissions<'a>> {
    let is_known_profile = |id: &str| builtin_permission_profile(id).is_some();
    let managed_default = requirements_toml.default_permissions.as_deref();
    let allowed_profiles = requirements_toml.allowed_permission_profiles.as_ref();
    if let Some(allowed) = allowed_profiles {
        for id in allowed.keys() {
            if !is_known_profile(id) {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("requirements.toml allowed_permission_profiles refers to undefined profile `{id}`"),
                ));
            }
        }
    }
    let fallback = managed_default.unwrap_or(BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS);
    let check_id = |id: &str| check_managed_profile_id(allowed_profiles, Some(id));
    if let Some(id) = managed_default {
        if !is_known_profile(id) {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!("requirements.toml default_permissions refers to undefined profile `{id}`"),
            ));
        }
        check_id(id)?;
    }
    if let Some(id) = default_permissions_override {
        check_id(id)?;
        return default_permissions(id, /*selected*/ true);
    }
    if let Some(configured) = configured_default_permissions {
        let Err(denial) = check_id(configured) else {
            return default_permissions(configured, /*selected*/ true);
        };
        check_id(fallback).map_err(|_| denial)?;
        startup_warnings.push(format!(
            "Configured value for `default_permissions` is disallowed by requirements; falling back from `{configured}` to required value `{fallback}`."
        ));
        return default_permissions(fallback, managed_default.is_some());
    }
    check_id(fallback)?;
    default_permissions(fallback, managed_default.is_some())
}

/// What loading this configuration without an override would refuse, before it is saved.
pub fn validate_default_permissions(
    cfg: &ConfigToml,
    requirements_toml: &ConfigRequirementsToml,
) -> std::io::Result<()> {
    let DefaultPermissions { profile_id, permission_profile, .. } = resolve_default_permissions(
        /*default_permissions_override*/ None,
        cfg.default_permissions.as_deref(),
        requirements_toml,
        &mut Vec::new(),
    )?;
    let allowed_profiles = requirements_toml.allowed_permission_profiles.as_ref();
    admit_permission_profile(allowed_profiles, Some(profile_id), &permission_profile)?;
    Ok(())
}

fn default_permissions(profile_id: &str, selected: bool) -> std::io::Result<DefaultPermissions<'_>> {
    let Some(permission_profile) = builtin_permission_profile(profile_id) else {
        let kind = if profile_id.starts_with(':') { "unknown built-in" } else { "undefined" };
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("default_permissions refers to {kind} profile `{profile_id}`"),
        ));
    };
    Ok(DefaultPermissions { profile_id, permission_profile, selected })
}
