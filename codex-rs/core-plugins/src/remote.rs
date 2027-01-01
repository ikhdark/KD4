//! The domain types of the remote plugin service and its shared client configuration.

use codex_app_server_protocol_types::INVALID_REQUEST_ERROR_CODE;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::PluginAuthPolicy;
use codex_app_server_protocol_types::PluginAvailability;
use codex_app_server_protocol_types::PluginInstallPolicy;
use codex_app_server_protocol_types::PluginInstallPolicySource;
use codex_app_server_protocol_types::PluginInterface;
use codex_http_client::RouteAwareClientPool;
use codex_plugin::PluginCapabilitySummary;
use codex_plugin::PluginId;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::sync::Arc;
use std::time::Duration;

mod catalog;
mod catalog_error;
mod directory_wire;
mod installed_inventory;
mod installed_seed;
mod marketplace_names;
mod plugin;
mod plugin_mutations;
mod plugin_summary;
mod remote_installed_plugin_sync;
mod share;
mod transport;

pub(crate) use crate::remote::installed_inventory::fetch_remote_installed_plugins;
pub(crate) use crate::remote::installed_inventory::fetch_remote_installed_plugins_partial;
pub use catalog::fetch_remote_marketplaces;
pub use crate::remote::installed_inventory::group_remote_installed_plugins_by_marketplaces;
pub(crate) use crate::remote::marketplace_names::is_remote_marketplace;
use crate::remote::installed_inventory::sort_remote_installed_plugins_by_marketplace;
pub use plugin::fetch_remote_plugin_detail;
pub use plugin::fetch_remote_plugin_detail_with_download_urls;
pub use plugin::fetch_remote_plugin_share_context;
pub use crate::remote::plugin_mutations::install_remote_plugin;
pub use crate::remote::plugin_mutations::resolve_remote_plugin_uninstall_target;
pub use crate::remote::plugin_mutations::uninstall_remote_plugin;
pub(crate) use transport::before_download_stall;
pub(crate) use transport::DOWNLOAD_TOTAL_TIMEOUT;
pub(crate) use transport::MAX_PLUGIN_JSON_BYTES;
pub(crate) use transport::PluginHttpResponseError;
use transport::authenticated_request;
pub(crate) use transport::decode_plugin_json;
use transport::ensure_chatgpt_auth;
use transport::fetch_installed_plugins_for_scope_with_client;
use transport::fetch_installed_plugins_for_scope_with_download_url;
pub(crate) use transport::read_plugin_http_response;
use transport::remote_plugin_service_url;
use transport::send_and_decode;

/// Names the files of this module in the error for one that is too large.
const REMOTE_PLUGIN_CACHE_LABEL: &str = "remote plugin cache";

pub(crate) use installed_seed::RemoteInstalledPluginSeedEntry;
pub(crate) use installed_seed::load_remote_installed_plugins_seed;
pub(crate) use installed_seed::remote_installed_plugins_seed_entries;
pub(crate) use installed_seed::remote_installed_plugins_seed_path;
pub(crate) use installed_seed::write_remote_installed_plugins_seed;

pub use remote_installed_plugin_sync::RemotePluginCacheMutationGuard;
pub(crate) use remote_installed_plugin_sync::SyncListeners;
pub(crate) use remote_installed_plugin_sync::invalidate_remote_installed_plugin_bundle_sync;
pub use remote_installed_plugin_sync::mark_remote_plugin_cache_mutation_in_flight;
pub(crate) use remote_installed_plugin_sync::maybe_start_remote_installed_plugin_bundle_sync;
pub use share::RemotePluginShareAccessPolicy;
pub use share::RemotePluginShareDiscoverability;
pub use share::RemotePluginSharePrincipal;
pub use share::RemotePluginSharePrincipalRole;
pub use share::RemotePluginSharePrincipalType;
pub use share::RemotePluginShareSaveResult;
pub use share::RemotePluginShareTarget;
pub use share::RemotePluginShareTargetRole;
pub use share::RemotePluginShareUpdateDiscoverability;
pub use share::RemotePluginShareUpdateTargetsResult;
pub use share::delete_remote_plugin_share;
pub use share::list_remote_plugin_shares;
pub use share::load_plugin_share_remote_ids_by_local_path;
pub use share::save_remote_plugin_share;
pub use share::update_remote_plugin_share_targets;
pub use catalog_error::RemotePluginCatalogError;
pub use marketplace_names::REMOTE_CREATED_BY_ME_MARKETPLACE_DISPLAY_NAME;
pub use marketplace_names::REMOTE_CREATED_BY_ME_MARKETPLACE_NAME;
pub use marketplace_names::REMOTE_GLOBAL_MARKETPLACE_DISPLAY_NAME;
pub use marketplace_names::REMOTE_GLOBAL_MARKETPLACE_NAME;
pub use marketplace_names::REMOTE_WORKSPACE_MARKETPLACE_DISPLAY_NAME;
pub use marketplace_names::REMOTE_WORKSPACE_MARKETPLACE_NAME;
pub use marketplace_names::REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME;
pub use marketplace_names::REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_DISPLAY_NAME;
pub use marketplace_names::REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME;
pub use marketplace_names::REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_DISPLAY_NAME;
pub use marketplace_names::REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME;
pub use marketplace_names::RemoteMarketplaceSource;
pub use marketplace_names::RemotePluginScope;
use directory_wire::RemotePluginDirectoryItem;
use directory_wire::RemotePluginInstalledItem;
use directory_wire::RemotePluginInstalledResponse;
use directory_wire::RemotePluginListResponse;
use directory_wire::RemotePluginMutationResponse;
use marketplace_names::remote_plugin_canonical_marketplace_name;
use marketplace_names::workspace_plugin_discoverability;
use plugin_summary::build_remote_plugin_summary;
use plugin_summary::non_empty_string;
use plugin_summary::remote_installed_plugin_to_cache_entry;
use plugin_summary::remote_plugin_share_context;
use plugin_summary::sort_remote_plugin_summaries_by_display_name;

const OAI_PRODUCT_SKU_HEADER: &str = "OAI-Product-Sku";
const CODEX_PRODUCT_SKU: &str = "codex";
const REMOTE_PLUGIN_CATALOG_TIMEOUT: Duration = Duration::from_secs(30);
const REMOTE_PLUGIN_LIST_TIMEOUT: Duration = Duration::from_secs(60);
const REMOTE_INSTALLED_PLUGIN_INVENTORY_TIMEOUT: Duration = Duration::from_secs(60);
const REMOTE_PLUGIN_LIST_PAGE_LIMIT: u32 = 200;
/// Upper bound on pages followed for one aggregate catalog listing.
const MAX_REMOTE_PLUGIN_LIST_PAGES: usize = 100;
/// Aggregate response body budget per directory, shared, or installed listing.
const MAX_REMOTE_PLUGIN_LIST_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct RemotePluginServiceConfig {
    pub chatgpt_base_url: String,
    pub(crate) http_clients: RouteAwareClientPool,
}

impl RemotePluginServiceConfig {
    pub fn new(chatgpt_base_url: String) -> Self {
        Self {
            chatgpt_base_url,
            http_clients:
                RouteAwareClientPool::with_chatgpt_cloudflare_cookies_without_request_logging(),
        }
    }

    pub fn http_clients(&self) -> &RouteAwareClientPool {
        &self.http_clients
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePluginUninstallTarget {
    pub plugin_id: PluginId,
    pub remote_plugin_id: String,
    pub fallback_capability_summary: PluginCapabilitySummary,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteMarketplace {
    pub name: String,
    pub display_name: String,
    pub plugins: Vec<RemotePluginSummary>,
}

#[derive(Debug)]
pub struct RemoteMarketplaceLoadFailure {
    pub marketplace_names: &'static [&'static str],
    pub error: Arc<RemotePluginCatalogError>,
}

#[derive(Debug, Default)]
pub struct RemoteMarketplaceListOutcome {
    pub marketplaces: Vec<RemoteMarketplace>,
    pub failures: Vec<RemoteMarketplaceLoadFailure>,
    pub successful_sources: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteInstalledPlugin {
    pub marketplace_name: String,
    pub id: String,
    pub version: Option<String>,
    pub name: String,
    pub enabled: bool,
    pub install_policy: PluginInstallPolicy,
    pub install_policy_source: Option<PluginInstallPolicySource>,
    pub must_show_installation_interstitial: Option<bool>,
    pub auth_policy: PluginAuthPolicy,
    pub availability: PluginAvailability,
    pub interface: Option<PluginInterface>,
    pub keywords: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemotePluginSummary {
    pub id: String,
    pub remote_plugin_id: String,
    pub version: Option<String>,
    pub local_version: Option<String>,
    pub name: String,
    pub share_context: Option<RemotePluginShareContext>,
    pub installed: bool,
    pub enabled: bool,
    pub install_policy: PluginInstallPolicy,
    pub install_policy_source: Option<PluginInstallPolicySource>,
    pub must_show_installation_interstitial: Option<bool>,
    pub auth_policy: PluginAuthPolicy,
    pub availability: PluginAvailability,
    pub interface: Option<PluginInterface>,
    pub keywords: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePluginShareContext {
    pub remote_plugin_id: String,
    pub remote_version: Option<String>,
    pub discoverability: RemotePluginShareDiscoverability,
    pub share_url: Option<String>,
    pub creator_account_user_id: Option<String>,
    pub creator_name: Option<String>,
    pub share_principals: Option<Vec<RemotePluginSharePrincipal>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemotePluginShareSummary {
    pub summary: RemotePluginSummary,
    pub local_plugin_path: Option<AbsolutePathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemotePluginDetail {
    pub marketplace_name: String,
    pub summary: RemotePluginSummary,
    pub share_url: Option<String>,
    pub description: Option<String>,
    pub release_version: Option<String>,
    pub bundle_download_url: Option<String>,
    pub app_manifest: Option<JsonValue>,
    pub app_ids: Vec<String>,
    pub app_templates: Vec<RemoteAppTemplate>,
    pub mcp_servers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAppTemplate {
    pub template_id: String,
    pub name: String,
    pub description: Option<String>,
    pub category: Option<String>,
    pub canonical_connector_id: Option<String>,
    pub logo_url: Option<String>,
    pub logo_url_dark: Option<String>,
    pub materialized_app_ids: Vec<String>,
    pub reason: Option<RemoteAppTemplateUnavailableReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RemoteAppTemplateUnavailableReason {
    NotConfiguredForWorkspace,
    NoActiveWorkspace,
}

pub fn is_valid_remote_plugin_id(plugin_id: &str) -> bool {
    !plugin_id.is_empty()
        && plugin_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '~')
}

pub fn validate_remote_plugin_id(plugin_id: &str) -> Result<(), JSONRPCErrorError> {
    if !is_valid_remote_plugin_id(plugin_id) {
        return Err(JSONRPCErrorError {
            code: INVALID_REQUEST_ERROR_CODE,
            message:
                "invalid remote plugin id: only ASCII letters, digits, `_`, `-`, and `~` are allowed"
                    .to_string(),
            data: None,
        });
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePluginInstallResult {
    pub app_ids_needing_auth: Option<Vec<String>>,
}
