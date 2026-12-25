//! The requirements.toml schema and its source-annotated twin.

mod network;
mod permissions;
mod runtime;
mod sandbox_mode;
mod source;

pub use self::network::NetworkConstraints;
pub use self::network::NetworkRequirementsToml;
pub use self::permissions::FilesystemConstraints;
pub use self::permissions::FilesystemDenyReadPattern;
pub use self::permissions::FilesystemRequirementsToml;
pub use self::permissions::PermissionsRequirementsToml;
pub use self::runtime::ConfigRequirements;
pub use self::runtime::ConstrainedWithSource;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

use super::requirements_exec_policy::RequirementsExecPolicyToml;
use crate::ManagedHooksRequirementsToml;
use crate::mcp_requirements::McpServerRequirement;
use crate::mcp_types::AppToolApproval;
pub use crate::permissions_toml::NetworkDomainPermissionToml;
pub use crate::permissions_toml::NetworkDomainPermissionsToml;
pub use crate::permissions_toml::NetworkUnixSocketPermissionToml;
pub use crate::permissions_toml::NetworkUnixSocketPermissionsToml;
use crate::types::WindowsSandboxModeToml;
pub use sandbox_mode::SandboxModeRequirement;
pub use sandbox_mode::sandbox_mode_requirement_for_permission_profile;
pub use source::RequirementSource;
pub use source::Sourced;

#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginRequirementsToml {
    pub mcp_servers: Option<BTreeMap<String, McpServerRequirement>>,
}

#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MarketplaceRequirementsToml {
    pub restrict_to_allowed_sources: Option<bool>,
    #[serde(default)]
    pub allowed_sources: BTreeMap<String, MarketplaceAllowedSourceToml>,
}

impl MarketplaceRequirementsToml {
    pub fn is_empty(&self) -> bool {
        self.restrict_to_allowed_sources.is_none() && self.allowed_sources.is_empty()
    }
}

/// Raw marketplace source rule whose active fields are interpreted after
/// requirements composition.
#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MarketplaceAllowedSourceToml {
    pub source: Option<MarketplaceAllowedSourceKind>,
    pub url: Option<String>,
    #[serde(rename = "ref")]
    pub ref_name: Option<String>,
    pub host_pattern: Option<String>,
    pub path: Option<PathBuf>,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MarketplaceAllowedSourceKind {
    Git,
    HostPattern,
    Local,
}

impl PluginRequirementsToml {
    pub fn is_empty(&self) -> bool {
        self.mcp_servers.as_ref().is_none_or(BTreeMap::is_empty)
    }
}

#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct ComputerUseRequirementsToml {
    pub allow_locked_computer_use: Option<bool>,
}

impl ComputerUseRequirementsToml {
    pub fn is_empty(&self) -> bool {
        self.allow_locked_computer_use.is_none()
    }
}

#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowsRequirementsToml {
    pub allowed_sandbox_implementations: Option<Vec<WindowsSandboxModeToml>>,
}

impl WindowsRequirementsToml {
    pub fn is_empty(&self) -> bool {
        self.allowed_sandbox_implementations.is_none()
    }
}

#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct FeatureRequirementsToml {
    #[serde(flatten)]
    pub entries: BTreeMap<String, bool>,
}

impl FeatureRequirementsToml {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct AppToolRequirementToml {
    pub approval_mode: Option<AppToolApproval>,
}

impl AppToolRequirementToml {
    pub fn is_empty(&self) -> bool {
        self.approval_mode.is_none()
    }
}

#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct AppToolsRequirementsToml {
    #[serde(default, flatten)]
    pub tools: BTreeMap<String, AppToolRequirementToml>,
}

impl AppToolsRequirementsToml {
    pub fn is_empty(&self) -> bool {
        self.tools.values().all(AppToolRequirementToml::is_empty)
    }
}

#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct AppRequirementToml {
    pub enabled: Option<bool>,
    pub tools: Option<AppToolsRequirementsToml>,
}

impl AppRequirementToml {
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self
                .tools
                .as_ref()
                .is_none_or(AppToolsRequirementsToml::is_empty)
    }
}

#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct AppsRequirementsToml {
    #[serde(default, flatten)]
    pub apps: BTreeMap<String, AppRequirementToml>,
}

impl AppsRequirementsToml {
    pub fn is_empty(&self) -> bool {
        self.apps.values().all(AppRequirementToml::is_empty)
    }
}

/// Base config deserialized from system `requirements.toml`.
#[derive(Deserialize, Debug, Clone, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ConfigRequirementsToml {
    pub allowed_approval_policies: Option<Vec<AskForApproval>>,
    pub allowed_sandbox_modes: Option<Vec<SandboxModeRequirement>>,
    pub allowed_permission_profiles: Option<BTreeMap<String, bool>>,
    pub default_permissions: Option<String>,
    pub remote_sandbox_config: Option<Vec<RemoteSandboxConfigToml>>,
    pub allow_managed_hooks_only: Option<bool>,
    pub allow_appshots: Option<bool>,
    pub allow_remote_control: Option<bool>,
    /// When false, denies ChatGPT sign-in and use of existing ChatGPT credentials.
    pub allow_chatgpt_login: Option<bool>,
    pub computer_use: Option<ComputerUseRequirementsToml>,
    pub windows: Option<WindowsRequirementsToml>,
    #[serde(rename = "features")]
    pub feature_requirements: Option<FeatureRequirementsToml>,
    pub hooks: Option<ManagedHooksRequirementsToml>,
    pub mcp_servers: Option<BTreeMap<String, McpServerRequirement>>,
    pub plugins: Option<BTreeMap<String, PluginRequirementsToml>>,
    pub marketplaces: Option<MarketplaceRequirementsToml>,
    pub apps: Option<AppsRequirementsToml>,
    pub rules: Option<RequirementsExecPolicyToml>,
    pub enforce_residency: Option<ResidencyRequirement>,
    #[serde(rename = "experimental_network")]
    pub network: Option<NetworkRequirementsToml>,
    pub permissions: Option<PermissionsRequirementsToml>,
    pub models: Option<ModelsRequirementsToml>,
}

#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelsRequirementsToml {
    pub new_thread: Option<NewThreadModelDefaultsToml>,
}

impl ModelsRequirementsToml {
    fn is_empty(&self) -> bool {
        self.new_thread
            .as_ref()
            .is_none_or(NewThreadModelDefaultsToml::is_empty)
    }
}

#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct NewThreadModelDefaultsToml {
    pub model: Option<String>,
    pub model_reasoning_effort: Option<ReasoningEffort>,
    pub service_tier: Option<String>,
}

impl NewThreadModelDefaultsToml {
    fn is_empty(&self) -> bool {
        self.model.is_none() && self.model_reasoning_effort.is_none() && self.service_tier.is_none()
    }
}

#[derive(Deserialize, Debug, Clone, PartialEq)]
pub struct RemoteSandboxConfigToml {
    pub hostname_patterns: Vec<String>,
    pub allowed_sandbox_modes: Vec<SandboxModeRequirement>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConfigRequirementsWithSources {
    pub allowed_approval_policies: Option<Sourced<Vec<AskForApproval>>>,
    pub allowed_sandbox_modes: Option<Sourced<Vec<SandboxModeRequirement>>>,
    pub allowed_permission_profiles: Option<Sourced<BTreeMap<String, bool>>>,
    pub default_permissions: Option<Sourced<String>>,
    pub allow_managed_hooks_only: Option<Sourced<bool>>,
    pub allow_appshots: Option<Sourced<bool>>,
    pub allow_remote_control: Option<Sourced<bool>>,
    pub allow_chatgpt_login: Option<Sourced<bool>>,
    pub computer_use: Option<Sourced<ComputerUseRequirementsToml>>,
    pub windows: Option<Sourced<WindowsRequirementsToml>>,
    pub feature_requirements: Option<Sourced<FeatureRequirementsToml>>,
    pub hooks: Option<Sourced<ManagedHooksRequirementsToml>>,
    pub mcp_servers: Option<Sourced<BTreeMap<String, McpServerRequirement>>>,
    pub plugins: Option<Sourced<BTreeMap<String, PluginRequirementsToml>>>,
    pub marketplaces: Option<Sourced<MarketplaceRequirementsToml>>,
    pub apps: Option<Sourced<AppsRequirementsToml>>,
    pub rules: Option<Sourced<RequirementsExecPolicyToml>>,
    pub enforce_residency: Option<Sourced<ResidencyRequirement>>,
    pub network: Option<Sourced<NetworkRequirementsToml>>,
    pub permissions: Option<Sourced<PermissionsRequirementsToml>>,
    pub models: Option<Sourced<ModelsRequirementsToml>>,
}

impl ConfigRequirementsWithSources {
    /// Whether removing source annotations would yield empty requirements.
    pub fn is_empty(&self) -> bool {
        let Self {
            allowed_approval_policies,
            allowed_sandbox_modes,
            allowed_permission_profiles,
            default_permissions,
            allow_managed_hooks_only,
            allow_appshots,
            allow_remote_control,
            allow_chatgpt_login,
            computer_use,
            windows,
            feature_requirements,
            hooks,
            mcp_servers,
            plugins,
            marketplaces,
            apps,
            rules,
            enforce_residency,
            network,
            permissions,
            models,
        } = self;
        allowed_approval_policies.is_none()
            && allowed_sandbox_modes.is_none()
            && allowed_permission_profiles.is_none()
            && default_permissions.is_none()
            && allow_managed_hooks_only.is_none()
            && allow_appshots.is_none()
            && allow_remote_control.is_none()
            && allow_chatgpt_login.is_none()
            && computer_use
                .as_deref()
                .is_none_or(ComputerUseRequirementsToml::is_empty)
            && windows
                .as_deref()
                .is_none_or(WindowsRequirementsToml::is_empty)
            && feature_requirements
                .as_deref()
                .is_none_or(FeatureRequirementsToml::is_empty)
            && hooks
                .as_deref()
                .is_none_or(ManagedHooksRequirementsToml::is_empty)
            && mcp_servers.is_none()
            && plugins
                .as_deref()
                .is_none_or(|plugins| plugins.values().all(PluginRequirementsToml::is_empty))
            && marketplaces
                .as_deref()
                .is_none_or(MarketplaceRequirementsToml::is_empty)
            && apps
                .as_deref()
                .is_none_or(AppsRequirementsToml::is_empty)
            && rules.is_none()
            && enforce_residency.is_none()
            && network.is_none()
            && permissions.is_none()
            && models
                .as_deref()
                .is_none_or(ModelsRequirementsToml::is_empty)
    }

    pub fn into_toml(self) -> ConfigRequirementsToml {
        let ConfigRequirementsWithSources {
            allowed_approval_policies,
            allowed_sandbox_modes,
            allowed_permission_profiles,
            default_permissions,
            allow_managed_hooks_only,
            allow_appshots,
            allow_remote_control,
            allow_chatgpt_login,
            computer_use,
            windows,
            feature_requirements,
            hooks,
            mcp_servers,
            plugins,
            marketplaces,
            apps,
            rules,
            enforce_residency,
            network,
            permissions,
            models,
        } = self;
        ConfigRequirementsToml {
            allowed_approval_policies: allowed_approval_policies.map(|sourced| sourced.value),
            allowed_sandbox_modes: allowed_sandbox_modes.map(|sourced| sourced.value),
            allowed_permission_profiles: allowed_permission_profiles.map(|sourced| sourced.value),
            default_permissions: default_permissions.map(|sourced| sourced.value),
            remote_sandbox_config: None,
            allow_managed_hooks_only: allow_managed_hooks_only.map(|sourced| sourced.value),
            allow_appshots: allow_appshots.map(|sourced| sourced.value),
            allow_remote_control: allow_remote_control.map(|sourced| sourced.value),
            allow_chatgpt_login: allow_chatgpt_login.map(|sourced| sourced.value),
            computer_use: computer_use.map(|sourced| sourced.value),
            windows: windows.map(|sourced| sourced.value),
            feature_requirements: feature_requirements.map(|sourced| sourced.value),
            hooks: hooks.map(|sourced| sourced.value),
            mcp_servers: mcp_servers.map(|sourced| sourced.value),
            plugins: plugins.map(|sourced| sourced.value),
            marketplaces: marketplaces.map(|sourced| sourced.value),
            apps: apps.map(|sourced| sourced.value),
            rules: rules.map(|sourced| sourced.value),
            enforce_residency: enforce_residency.map(|sourced| sourced.value),
            network: network.map(|sourced| sourced.value),
            permissions: permissions.map(|sourced| sourced.value),
            models: models.map(|sourced| sourced.value),
        }
    }
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ResidencyRequirement {
    Us,
}

impl ConfigRequirementsToml {
    pub fn is_empty(&self) -> bool {
        let Self {
            allowed_approval_policies,
            allowed_sandbox_modes,
            allowed_permission_profiles,
            default_permissions,
            remote_sandbox_config,
            allow_managed_hooks_only,
            allow_appshots,
            allow_remote_control,
            allow_chatgpt_login,
            computer_use,
            windows,
            feature_requirements,
            hooks,
            mcp_servers,
            plugins,
            marketplaces,
            apps,
            rules,
            enforce_residency,
            network,
            permissions,
            models,
        } = self;
        allowed_approval_policies.is_none()
            && allowed_sandbox_modes.is_none()
            && allowed_permission_profiles.is_none()
            && default_permissions.is_none()
            && remote_sandbox_config.is_none()
            && allow_managed_hooks_only.is_none()
            && allow_appshots.is_none()
            && allow_remote_control.is_none()
            && allow_chatgpt_login.is_none()
            && computer_use
                .as_ref()
                .is_none_or(ComputerUseRequirementsToml::is_empty)
            && windows
                .as_ref()
                .is_none_or(WindowsRequirementsToml::is_empty)
            && feature_requirements
                .as_ref()
                .is_none_or(FeatureRequirementsToml::is_empty)
            && hooks
                .as_ref()
                .is_none_or(ManagedHooksRequirementsToml::is_empty)
            && mcp_servers.is_none()
            && plugins
                .as_ref()
                .is_none_or(|plugins| plugins.values().all(PluginRequirementsToml::is_empty))
            && marketplaces
                .as_ref()
                .is_none_or(MarketplaceRequirementsToml::is_empty)
            && apps
                .as_ref()
                .is_none_or(AppsRequirementsToml::is_empty)
            && rules.is_none()
            && enforce_residency.is_none()
            && network.is_none()
            && permissions.is_none()
            && models
                .as_ref()
                .is_none_or(ModelsRequirementsToml::is_empty)
    }
}
