//! Shared plugin package models, source providers, identifiers, and telemetry summaries.

mod apps;
mod capability_summary;
mod load_outcome;
pub mod manifest;
pub mod mention_syntax;
mod namespace;
mod plugin_id;
mod provider;

pub use apps::AppConnectorId;
pub use apps::AppDeclaration;
pub use apps::app_connector_ids_from_declarations;
pub use capability_summary::PluginCapabilitySummary;
pub use capability_summary::prompt_safe_plugin_description;
use codex_config::HookEventsToml;
use codex_utils_absolute_path::AbsolutePathBuf;
pub use load_outcome::LoadedPlugin;
pub use load_outcome::PluginLoadOutcome;
pub use namespace::DISCOVERABLE_PLUGIN_MANIFEST_PATHS;
pub use namespace::find_plugin_manifest_path;
pub use namespace::PluginManifestReadError;
pub use namespace::plugin_namespace_for_root_uri;
pub use namespace::try_plugin_namespace_for_root_uri;
pub use plugin_id::PluginId;
pub use plugin_id::PluginIdError;
pub use plugin_id::validate_plugin_segment;
pub use provider::PluginResourceLocator;
pub use provider::ResolvedPlugin;
pub use provider::ResolvedPluginError;
pub use provider::ResolvedPluginLocation;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginHookSource {
    pub plugin_id: PluginId,
    pub plugin_root: AbsolutePathBuf,
    pub plugin_data_root: AbsolutePathBuf,
    pub source_path: AbsolutePathBuf,
    pub source_relative_path: String,
    pub hooks: HookEventsToml,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginTelemetryMetadata {
    /// Local plugin identifier used by Codex configuration and the plugin cache,
    /// when it has been resolved.
    pub plugin_id: Option<PluginId>,
    /// Optional backend identifier for remote plugins.
    pub remote_plugin_id: Option<String>,
    pub capability_summary: Option<PluginCapabilitySummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PluginSkillRoot {
    pub path: AbsolutePathBuf,
    pub plugin_id: String,
    pub plugin_namespace: String,
    pub plugin_root: AbsolutePathBuf,
}
