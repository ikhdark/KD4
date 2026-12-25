//! Owns choosing the permission profile a configuration starts with.

use std::io::ErrorKind;

use codex_config::ConfigRequirementsToml;
use codex_config::permissions_toml::PermissionsToml;

use crate::config::is_builtin_permission_profile_name;
use crate::config::permission_admission::check_managed_profile_id;
use crate::config::permissions::BUILT_IN_DANGER_FULL_ACCESS_PROFILE;

pub(in crate::config) fn merge_managed_permission_profiles(
    configured_permissions: Option<&PermissionsToml>,
    requirements_toml: &ConfigRequirementsToml,
) -> std::io::Result<Option<PermissionsToml>> {
    let managed_profiles = requirements_toml
        .permissions
        .as_ref()
        .map(|permissions| &permissions.profiles)
        .filter(|profiles| !profiles.is_empty());
    let Some(managed_profiles) = managed_profiles else {
        return Ok(configured_permissions.cloned());
    };

    let mut merged_permissions = configured_permissions.cloned().unwrap_or_default();
    for (profile_id, managed_profile) in managed_profiles {
        if merged_permissions.entries.contains_key(profile_id) {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "requirements.toml permissions profile `{profile_id}` conflicts with a config-defined profile of the same name"
                ),
            ));
        }
        merged_permissions
            .entries
            .insert(profile_id.clone(), managed_profile.clone());
    }

    Ok(Some(merged_permissions))
}

pub(in crate::config) fn resolve_default_permissions<'a>(
    profiles: Option<&PermissionsToml>,
    default_permissions_override: Option<&'a str>,
    configured_default_permissions: Option<&'a str>,
    requirements_toml: &'a ConfigRequirementsToml,
    startup_warnings: &mut Vec<String>,
) -> std::io::Result<Option<&'a str>> {
    let is_known_profile = |id: &str| {
        is_builtin_permission_profile_name(id)
            || profiles.is_some_and(|profiles| profiles.entries.contains_key(id))
    };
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
        return Ok(Some(id));
    }
    if let Some(configured) = configured_default_permissions {
        let Err(denial) = check_id(configured) else {
            return Ok(Some(configured));
        };
        if codex_sandboxing::is_retrieval_profile(configured) {
            return Err(denial.into());
        }
        let fallback = managed_default.unwrap_or(BUILT_IN_DANGER_FULL_ACCESS_PROFILE);
        check_id(fallback).map_err(|_| denial)?;
        startup_warnings.push(format!(
            "Configured value for `default_permissions` is disallowed by requirements; falling back from `{configured}` to required value `{fallback}`."
        ));
        return Ok(managed_default);
    }
    if managed_default.is_none() && profiles.is_some_and(|profiles| !profiles.is_empty()) {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "config defines `[permissions]` profiles but does not set `default_permissions`",
        ));
    }
    check_id(managed_default.unwrap_or(BUILT_IN_DANGER_FULL_ACCESS_PROFILE))?;
    Ok(managed_default)
}
