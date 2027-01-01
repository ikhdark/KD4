pub mod account_snapshot;
mod app_info;
pub mod bounded_json;
mod directory;
pub mod merge;
mod metadata;
mod plugin_config;
mod snapshot;

pub use app_info::AppBranding;
pub use app_info::AppInfo;
pub use app_info::AppMetadata;
pub use app_info::AppReview;
pub use app_info::AppScreenshot;
pub use directory::DirectoryApp;
pub use directory::DirectoryListResponse;
pub use directory::budget::DirectoryPageBudget;
pub use directory::cache::CONNECTORS_CACHE_TTL;
pub use directory::cache::ConnectorDirectoryCacheContext;
pub use directory::cache::cached_directory_connectors_async;
pub use directory::refresh::DirectoryRefreshError;
pub use directory::refresh::list_connector_directory;
pub use directory::refresh::list_connector_directory_with_budget;
pub use plugin_config::parse_plugin_app_config;
pub use plugin_config::parse_plugin_app_config_value;
pub use snapshot::ConnectorSnapshot;

/// Connector identity is case-sensitive; whitespace is never part of an ID.
pub fn canonical_connector_id(id: &str) -> Option<&str> {
    let id = id.trim();
    (!id.is_empty()).then_some(id)
}
