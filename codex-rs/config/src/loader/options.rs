//! Owns what a caller may override about where config layers are loaded from.

use std::path::Path;

use codex_utils_absolute_path::AbsolutePathBuf;

use crate::CloudConfigBundleLoader;
use crate::ProfileV2Name;

const CONFIG_PROFILE_V2_SUFFIX: &str = ".config.toml";

/// User-facing config loading behavior that is not part of the config document.
#[derive(Debug, Default, Clone)]
pub struct ConfigLoadOptions {
    pub loader_overrides: LoaderOverrides,
    pub strict_config: bool,
    pub cloud_config_bundle: CloudConfigBundleLoader,
}

/// Which user-owned layers a caller selects or leaves out.
#[derive(Debug, Default, Clone)]
pub struct LoaderOverrides {
    pub user_config_profile: Option<ProfileV2Name>,
    pub ignore_user_config: bool,
    pub ignore_user_and_project_exec_policy_rules: bool,
}

impl LoaderOverrides {
    pub fn user_config_path(&self, codex_home: &Path) -> AbsolutePathBuf {
        match self.user_config_profile.as_ref() {
            Some(profile) => resolve_profile_v2_config_path(codex_home, profile),
            None => {
                AbsolutePathBuf::resolve_path_against_base(crate::CONFIG_TOML_FILE, codex_home)
            }
        }
    }
}

/// Resolve a named profile to its standard overlay file under Codex home.
fn resolve_profile_v2_config_path(
    codex_home: &Path,
    profile_name: &ProfileV2Name,
) -> AbsolutePathBuf {
    AbsolutePathBuf::resolve_path_against_base(
        format!("{profile_name}{CONFIG_PROFILE_V2_SUFFIX}"),
        codex_home,
    )
}
