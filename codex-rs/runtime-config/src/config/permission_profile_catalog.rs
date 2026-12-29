//! The permission profiles clients can list, with their availability.

use codex_config::ConfigLayerStack;

use super::permission_admission::admit_permission_profile;
use super::permissions::builtin_permission_profiles;

/// A permission profile exposed to clients together with its effective availability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionProfileCatalogEntry {
    pub id: &'static str,
    pub allowed: bool,
}

/// Builds the effective permission profile catalog for a config layer stack.
pub fn permission_profile_catalog(
    config_layer_stack: &ConfigLayerStack,
) -> Vec<PermissionProfileCatalogEntry> {
    let allowed_profiles =
        config_layer_stack.requirements_toml().allowed_permission_profiles.as_ref();
    builtin_permission_profiles()
        .map(|(id, permission_profile)| PermissionProfileCatalogEntry {
            id,
            allowed: admit_permission_profile(allowed_profiles, Some(id), &permission_profile)
                .is_ok(),
        })
        .collect()
}
