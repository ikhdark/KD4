use codex_utils_absolute_path::AbsolutePathBuf;
use serde_json::Value as JsonValue;

/// Provenance for one layer in the effective Codex configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigLayerSource {
    /// Managed preferences delivered by MDM.
    Mdm { domain: String, key: String },
    /// Host-wide configuration loaded from a file.
    System { file: AbsolutePathBuf },
    /// Configuration from the cloud bundle's baseline tier.
    CloudBaseline { id: String, name: String },
    /// Configuration from the cloud bundle's legacy enterprise tier.
    EnterpriseManaged { id: String, name: String },
    /// Configuration from the cloud bundle's system overlay tier.
    CloudSystemOverlay { id: String, name: String },
    /// User configuration, optionally augmented by a selected profile.
    User {
        file: AbsolutePathBuf,
        profile: Option<String>,
    },
    /// Configuration loaded from a project's `.codex` directory.
    Project { dot_codex_folder: AbsolutePathBuf },
    /// Overrides supplied for the current session.
    SessionFlags,
    /// Legacy managed configuration loaded from a file.
    LegacyManagedConfigTomlFromFile { file: AbsolutePathBuf },
    /// Legacy managed configuration delivered by MDM.
    LegacyManagedConfigTomlFromMdm,
}

impl ConfigLayerSource {
    /// A setting from a layer with a higher precedence overrides a setting
    /// from a layer with a lower precedence.
    pub fn precedence(&self) -> i16 {
        match self {
            ConfigLayerSource::Mdm { .. } => 0,
            ConfigLayerSource::CloudBaseline { .. } => 5,
            ConfigLayerSource::System { .. } => 10,
            ConfigLayerSource::EnterpriseManaged { .. } => 15,
            ConfigLayerSource::CloudSystemOverlay { .. } => 16,
            ConfigLayerSource::User { profile, .. } => {
                if profile.is_some() {
                    21
                } else {
                    20
                }
            }
            ConfigLayerSource::Project { .. } => 25,
            ConfigLayerSource::SessionFlags => 30,
            ConfigLayerSource::LegacyManagedConfigTomlFromFile { .. } => 40,
            ConfigLayerSource::LegacyManagedConfigTomlFromMdm => 50,
        }
    }
}

/// Compares precedence first and breaks ties by source identity.
impl PartialOrd for ConfigLayerSource {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        use std::cmp::Ordering;

        let precedence = self.precedence().cmp(&other.precedence());
        if precedence != Ordering::Equal {
            return Some(precedence);
        }

        // Order within a tier only for source comparisons, not for stacking.
        Some(match (self, other) {
            (
                Self::Mdm { domain, key },
                Self::Mdm { domain: rhs_domain, key: rhs_key },
            ) => (domain, key).cmp(&(rhs_domain, rhs_key)),
            (Self::System { file }, Self::System { file: rhs })
            | (
                Self::LegacyManagedConfigTomlFromFile { file },
                Self::LegacyManagedConfigTomlFromFile { file: rhs },
            ) => file.cmp(rhs),
            (Self::CloudBaseline { id, name }, Self::CloudBaseline { id: rhs_id, name: rhs_name })
            | (
                Self::EnterpriseManaged { id, name },
                Self::EnterpriseManaged { id: rhs_id, name: rhs_name },
            )
            | (
                Self::CloudSystemOverlay { id, name },
                Self::CloudSystemOverlay { id: rhs_id, name: rhs_name },
            ) => (id, name).cmp(&(rhs_id, rhs_name)),
            (
                Self::User { file, profile },
                Self::User { file: rhs_file, profile: rhs_profile },
            ) => (file, profile).cmp(&(rhs_file, rhs_profile)),
            (Self::Project { dot_codex_folder }, Self::Project { dot_codex_folder: rhs }) => {
                dot_codex_folder.cmp(rhs)
            }
            (Self::SessionFlags, Self::SessionFlags)
            | (Self::LegacyManagedConfigTomlFromMdm, Self::LegacyManagedConfigTomlFromMdm) => {
                Ordering::Equal
            }
            _ => return None,
        })
    }
}

/// Identity and version information for a configuration layer.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigLayerMetadata {
    pub name: ConfigLayerSource,
    pub version: String,
}

/// A materialized configuration layer and its provenance.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigLayer {
    pub name: ConfigLayerSource,
    pub version: String,
    pub config: JsonValue,
    pub disabled_reason: Option<String>,
}

pub fn format_config_layer_source(source: &ConfigLayerSource, config_toml_file: &str) -> String {
    match source {
        ConfigLayerSource::Mdm { domain, key } => {
            format!("MDM ({domain}:{key})")
        }
        ConfigLayerSource::System { file } => {
            format!("system ({})", file.as_path().display())
        }
        ConfigLayerSource::CloudBaseline { id, name } => {
            format!("cloud baseline ({name}, {id})")
        }
        ConfigLayerSource::EnterpriseManaged { id, name } => {
            format!("enterprise-managed ({name}, {id})")
        }
        ConfigLayerSource::CloudSystemOverlay { id, name } => {
            format!("cloud system overlay ({name}, {id})")
        }
        ConfigLayerSource::User { file, .. } => {
            format!("user ({})", file.as_path().display())
        }
        ConfigLayerSource::Project { dot_codex_folder } => {
            format!(
                "project ({}/{config_toml_file})",
                dot_codex_folder.as_path().display()
            )
        }
        ConfigLayerSource::SessionFlags => "session-flags".to_string(),
        ConfigLayerSource::LegacyManagedConfigTomlFromFile { file } => {
            format!("legacy managed_config.toml ({})", file.as_path().display())
        }
        ConfigLayerSource::LegacyManagedConfigTomlFromMdm => {
            "legacy managed_config.toml (MDM)".to_string()
        }
    }
}
