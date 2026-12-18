pub mod accessible;
mod app_info;
mod app_tool_policy;
mod directory;
mod directory_cache;
mod directory_refresh;
pub mod filter;
pub mod merge;
pub mod metadata;
mod plugin_config;
mod runtime_projection;
mod snapshot;

pub use app_info::AppBranding;
pub use app_info::AppInfo;
pub use app_info::AppMetadata;
pub use app_info::AppReview;
pub use app_info::AppScreenshot;
pub use app_tool_policy::AppToolPolicy;
pub use app_tool_policy::AppToolPolicyEvaluator;
pub use app_tool_policy::AppToolPolicyInput;
pub use app_tool_policy::app_is_enabled;
pub use app_tool_policy::apps_config_from_layer_stack;
pub use directory::DirectoryApp;
pub use directory::DirectoryListResponse;
pub use directory_cache::CONNECTORS_CACHE_TTL;
pub use directory_cache::ConnectorDirectoryCacheContext;
pub use directory_cache::ConnectorDirectoryCacheKey;
pub use directory_cache::cached_directory_connectors;
pub use directory_cache::cached_directory_connectors_async;
pub use directory_refresh::DirectoryRefreshError;
pub use directory_refresh::list_connector_directory;
pub use plugin_config::parse_plugin_app_config;
pub use plugin_config::parse_plugin_app_config_value;
pub use runtime_projection::ConnectorRuntimeTool;
pub use runtime_projection::InstalledConnectorRuntime;
pub use runtime_projection::connector_tool_is_synthetic;
pub use runtime_projection::installed_connector_runtime;
pub use snapshot::ConnectorSnapshot;
pub use snapshot::PluginConnectorSource;

/// Connector identity is case-sensitive; whitespace is never part of an ID.
pub fn canonical_connector_id(id: &str) -> Option<&str> {
    let id = id.trim();
    (!id.is_empty()).then_some(id)
}
