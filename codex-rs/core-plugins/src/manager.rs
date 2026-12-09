use super::LoadedPlugin;
use super::PluginLoadOutcome;
use crate::app_mcp_routing::apply_app_mcp_routing_policy;
use crate::is_openai_curated_marketplace_name;
use crate::loader::PluginHookLoadOutcome;
use crate::loader::configured_curated_plugin_ids_from_codex_home;
use crate::loader::curated_plugin_cache_version;
use crate::loader::load_plugin_apps_from_manifest;
use crate::loader::load_plugin_hooks;
use crate::loader::load_plugin_hooks_from_layer_stack;
use crate::loader::load_plugin_mcp_servers_from_manifest;
use crate::loader::load_plugin_skill_roots_from_layer_stack;
use crate::loader::load_plugin_skills;
use crate::loader::load_plugins_from_layer_stack;
use crate::loader::materialize_marketplace_plugin_source;
use crate::loader::plugin_capability_summary_from_root;
use crate::loader::plugin_load_warnings;
use crate::loader::refresh_curated_plugin_cache;
use crate::loader::refresh_non_curated_plugin_cache_from_marketplaces;
use crate::loader::refresh_non_curated_plugin_cache_if_contents_changed_detailed;
use crate::loader::remote_installed_plugin_seed_to_config;
use crate::loader::remote_installed_plugins_to_config;
use crate::manifest::PluginManifestInterface;
use crate::manifest::load_plugin_manifest;
use crate::manifest::load_plugin_manifest_at_path;
use crate::marketplace::ConfiguredMarketplaceRootObservation;
use crate::marketplace::MarketplaceDiscoveryCache;
use crate::marketplace::MarketplaceError;
use crate::marketplace::MarketplaceInterface;
use crate::marketplace::MarketplaceListError;
use crate::marketplace::MarketplaceListOutcome;
use crate::marketplace::MarketplaceListingMode;
use crate::marketplace::MarketplacePluginAuthPolicy;
use crate::marketplace::MarketplacePluginManifestFallback;
use crate::marketplace::MarketplacePluginPolicy;
use crate::marketplace::MarketplacePluginSource;
use crate::marketplace::ResolvedMarketplacePlugin;
use crate::marketplace::find_installable_marketplace_plugin;
use crate::marketplace::find_marketplace_plugin;
use crate::marketplace::home_dir;
use crate::marketplace::list_configured_marketplaces_with_home;
use crate::marketplace::plugin_interface_with_marketplace_category;
use crate::marketplace_policy::MarketplacePolicy;
use crate::marketplace_policy::configured_plugins_from_stack;
use crate::marketplace_upgrade::ConfiguredMarketplaceUpgradeError;
use crate::marketplace_upgrade::ConfiguredMarketplaceUpgradeOutcome;
use crate::marketplace_upgrade::ConfigLayerReload;
use crate::marketplace_upgrade::upgrade_configured_git_marketplaces;
use crate::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use crate::remote::RecommendedPluginsMode;
use crate::remote::RemoteInstalledPlugin;
use crate::remote::RemoteInstalledPluginSeedEntry;
use crate::remote::RemotePluginCatalogError;
use crate::remote::RemotePluginServiceConfig;
use crate::remote_legacy::RemotePluginFetchError;
use crate::startup_sync::curated_plugins_api_marketplace_path;
use crate::startup_sync::curated_plugins_repo_path;
use crate::startup_sync::lock_curated_plugins_catalog;
use crate::startup_sync::read_curated_plugins_sha;
use crate::startup_sync::sync_openai_plugins_repo;
use crate::store::PluginStore;
use crate::store::PluginStoreError;
use crate::tool_suggest_metadata::ToolSuggestMetadataCache;
use codex_analytics::AnalyticsEventsClient;
use codex_analytics::PluginInstallSource;
use codex_config::ConfigLayerStack;
use codex_config::PluginConfigEdit;
use codex_config::apply_user_plugin_config_edits_blocking;
use codex_config::restore_user_plugin_enabled_blocking;
use codex_config::set_user_plugin_enabled_blocking_with_restore;
use codex_config::types::PluginConfig;
use codex_config::types::ToolSuggestDisabledTool;
use codex_config::types::ToolSuggestDiscoverableType;
use codex_core_skills::PluginSkillSnapshots;
use codex_core_skills::SkillMetadata;
use codex_core_skills::config_rules::SkillConfigRules;
use codex_hooks::plugin_hook_declarations;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_plugin::AppConnectorId;
use codex_plugin::PluginCapabilitySummary;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_plugin::PluginSkillRoot;
use codex_plugin::PluginTelemetryMetadata;
use codex_plugin::app_connector_ids_from_declarations;
use codex_plugin::prompt_safe_plugin_description;
use codex_protocol::auth::AuthMode;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::Product;
use codex_tools::DiscoverablePluginInfo;
use codex_tools::DiscoverableTool;
use codex_tools::filter_request_plugin_install_discoverable_tools_for_client;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::Weak;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::OnceCell;
use tokio::sync::Semaphore;
use tokio::sync::watch;
use tracing::instrument;
use tracing::warn;

static CURATED_REPO_SYNC_HOMES: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

const FEATURED_PLUGIN_IDS_CACHE_TTL: std::time::Duration =
    std::time::Duration::from_secs(60 * 60 * 3);
const RECOMMENDED_PLUGIN_RETRY_COOLDOWN: Duration = Duration::from_secs(15);
const NON_CURATED_PLUGIN_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct PluginsConfigInput {
    pub config_layer_stack: Arc<ConfigLayerStack>,
    pub plugins_enabled: bool,
    pub remote_plugin_enabled: bool,
    pub chatgpt_base_url: String,
    pub http_client_factory: HttpClientFactory,
}

impl PluginsConfigInput {
    pub fn new(
        config_layer_stack: impl Into<Arc<ConfigLayerStack>>,
        plugins_enabled: bool,
        remote_plugin_enabled: bool,
        chatgpt_base_url: String,
    ) -> Self {
        Self::new_with_http_client_factory(
            config_layer_stack,
            plugins_enabled,
            remote_plugin_enabled,
            chatgpt_base_url,
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        )
    }

    pub fn new_with_http_client_factory(
        config_layer_stack: impl Into<Arc<ConfigLayerStack>>,
        plugins_enabled: bool,
        remote_plugin_enabled: bool,
        chatgpt_base_url: String,
        http_client_factory: HttpClientFactory,
    ) -> Self {
        Self {
            config_layer_stack: config_layer_stack.into(),
            plugins_enabled,
            remote_plugin_enabled,
            chatgpt_base_url,
            http_client_factory,
        }
    }
}

/// Inputs used to select endpoint-backed plugin install candidates.
pub struct RecommendedPluginCandidatesInput<'a> {
    pub plugins_config: &'a PluginsConfigInput,
    pub loaded_plugins: &'a PluginLoadOutcome,
    pub auth: Option<&'a CodexAuth>,
    pub disabled_tools: &'a [ToolSuggestDisabledTool],
    pub app_server_client_name: Option<&'a str>,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct FeaturedPluginIdsCacheKey {
    chatgpt_base_url: String,
    account_id: Option<String>,
    chatgpt_user_id: Option<String>,
    is_workspace_account: bool,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct RecommendedPluginsCacheKey {
    chatgpt_base_url: String,
    account_id: Option<String>,
    chatgpt_user_id: Option<String>,
    is_workspace_account: bool,
    generation: u64,
}

#[derive(Clone)]
struct CachedFeaturedPluginIds {
    key: FeaturedPluginIdsCacheKey,
    expires_at: Instant,
    featured_plugin_ids: Vec<String>,
}

struct RemoteInstalledPluginsCacheRefreshRequest {
    service_config: RemotePluginServiceConfig,
    auth: Option<CodexAuth>,
    generation: u64,
    notify: RemoteInstalledPluginsCacheRefreshNotify,
    // App-server attaches side effects such as skills metadata invalidation and MCP refreshes when
    // remote installed state changes.
    on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
}

#[derive(Clone, Copy)]
enum RemoteInstalledPluginsCacheRefreshNotify {
    IfCacheChanged,
    // Remote mutations may change local bundles or active MCP state even when the installed set is
    // unchanged. Notify after `/installed` succeeds so MCP refreshes are ordered after the remote
    // installed cache.
    AfterSuccessfulRefresh,
}

#[derive(Default)]
struct RemoteInstalledPluginsCacheRefreshState {
    requested: Option<(RemoteInstalledPluginsCacheRefreshRequest, watch::Sender<Option<u64>>)>,
    active: Option<ActiveInstalledPluginsRefresh>,
    in_flight: bool,
}

struct ActiveInstalledPluginsRefresh {
    authority: RemoteRefreshAuthority,
    completion: watch::Sender<Option<u64>>,
    ticket: u64,
    notify: RemoteInstalledPluginsCacheRefreshNotify,
    callback: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
}

#[derive(PartialEq, Eq)]
struct RemoteRefreshAuthority {
    base_url: String,
    proxy_policy: OutboundProxyPolicy,
    auth_mode: Option<AuthMode>,
    account_id: Option<String>,
    user_id: Option<String>,
    lifecycle_id: Option<String>,
    is_workspace_account: bool,
    generation: u64,
}

impl RemoteRefreshAuthority {
    fn new(config: &RemotePluginServiceConfig, auth: Option<&CodexAuth>, generation: u64) -> Self {
        Self {
            base_url: config.chatgpt_base_url.clone(),
            proxy_policy: config.outbound_proxy_policy(),
            auth_mode: auth.map(CodexAuth::api_auth_mode),
            account_id: auth.and_then(CodexAuth::get_account_id),
            user_id: auth.and_then(CodexAuth::get_chatgpt_user_id),
            lifecycle_id: auth.and_then(CodexAuth::lifecycle_id),
            is_workspace_account: auth.is_some_and(CodexAuth::is_workspace_account),
            generation,
        }
    }
}

/// Stands in for remote installed state until this process accepts an `/installed`
/// observation, so plugin loads that run before the startup fetch answers see the
/// startup account's last accepted set instead of none.
///
/// Armed once at plugin startup and read from disk on first use. An accepted
/// observation or a clear retires it; an account change also outdates its generation.
#[derive(Clone, Default)]
enum RemoteInstalledPluginsSeed {
    #[default]
    Inactive,
    Pending {
        generation: u64,
        path: PathBuf,
    },
    Loaded {
        generation: u64,
        plugins: Arc<[RemoteInstalledPluginSeedEntry]>,
    },
}

struct GlobalRemoteCatalogCacheRefreshRequest {
    service_config: RemotePluginServiceConfig,
    auth: Option<CodexAuth>,
    generation: u64,
}

#[derive(Default)]
struct GlobalRemoteCatalogCacheRefreshState {
    requested: Option<GlobalRemoteCatalogCacheRefreshRequest>,
    active: Option<RemoteRefreshAuthority>,
    in_flight: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PluginListBackgroundTaskOptions {
    pub refresh_global_remote_catalog_cache: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct NonCuratedCacheRefreshRequest {
    scopes: Vec<(ConfigLayerStackIdentity, Vec<AbsolutePathBuf>)>,
}

#[derive(Default)]
struct NonCuratedCacheRefreshState {
    requested: Option<NonCuratedCacheRefreshRequest>,
    last_refreshed: Option<(NonCuratedCacheRefreshRequest, Instant)>,
    in_flight: bool,
    on_effective_plugins_changed: Option<EffectivePluginsChangedNotifier>,
}

/// Delivers the host's effective-plugins callback from a background worker thread.
///
/// Local cache refreshes run on plain threads, while host callbacks may spawn follow-up tasks
/// such as MCP refreshes, so the callback runs inside the runtime that scheduled the work.
#[derive(Clone)]
struct EffectivePluginsChangedNotifier {
    runtime: Option<tokio::runtime::Handle>,
    callback: Arc<dyn Fn() + Send + Sync + 'static>,
}

impl EffectivePluginsChangedNotifier {
    fn capture(callback: Option<Arc<dyn Fn() + Send + Sync + 'static>>) -> Option<Self> {
        let callback = callback?;
        Some(Self {
            runtime: tokio::runtime::Handle::try_current().ok(),
            callback,
        })
    }

    fn notify(&self) {
        let _runtime = self.runtime.as_ref().map(tokio::runtime::Handle::enter);
        (self.callback)();
    }
}

#[derive(Default)]
struct ConfiguredMarketplaceUpgradeState {
    in_flight: bool,
}

fn remote_plugin_service_config(config: &PluginsConfigInput) -> RemotePluginServiceConfig {
    RemotePluginServiceConfig::new(
        config.chatgpt_base_url.clone(),
        config.http_client_factory.clone(),
    )
}

fn featured_plugin_ids_cache_key(
    config: &PluginsConfigInput,
    auth: Option<&CodexAuth>,
) -> FeaturedPluginIdsCacheKey {
    FeaturedPluginIdsCacheKey {
        chatgpt_base_url: config.chatgpt_base_url.clone(),
        account_id: auth.and_then(CodexAuth::get_account_id),
        chatgpt_user_id: auth.and_then(CodexAuth::get_chatgpt_user_id),
        is_workspace_account: auth.is_some_and(CodexAuth::is_workspace_account),
    }
}

fn recommended_plugins_cache_key(
    config: &PluginsConfigInput,
    auth: Option<&CodexAuth>,
    generation: u64,
) -> RecommendedPluginsCacheKey {
    RecommendedPluginsCacheKey {
        chatgpt_base_url: config.chatgpt_base_url.clone(),
        account_id: auth.and_then(CodexAuth::get_account_id),
        chatgpt_user_id: auth.and_then(CodexAuth::get_chatgpt_user_id),
        is_workspace_account: auth.is_some_and(CodexAuth::is_workspace_account),
        generation,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstallRequest {
    pub plugin_name: String,
    pub marketplace_path: AbsolutePathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginReadRequest {
    pub plugin_name: String,
    pub marketplace_path: AbsolutePathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstallOutcome {
    pub plugin_id: PluginId,
    pub plugin_version: String,
    pub installed_path: AbsolutePathBuf,
    pub auth_policy: MarketplacePluginAuthPolicy,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginReadOutcome {
    pub marketplace_name: String,
    pub marketplace_path: Option<AbsolutePathBuf>,
    pub plugin: PluginDetail,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginDetail {
    pub id: String,
    pub name: String,
    pub local_version: Option<String>,
    pub description: Option<String>,
    pub source: MarketplacePluginSource,
    pub policy: MarketplacePluginPolicy,
    pub interface: Option<PluginManifestInterface>,
    pub keywords: Vec<String>,
    pub installed: bool,
    pub enabled: bool,
    pub skills: Vec<SkillMetadata>,
    pub disabled_skill_paths: HashSet<AbsolutePathBuf>,
    pub hooks: Vec<PluginHookSummary>,
    pub apps: Vec<AppConnectorId>,
    pub app_category_by_id: HashMap<String, String>,
    pub mcp_server_names: Vec<String>,
    pub details_unavailable_reason: Option<PluginDetailsUnavailableReason>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginHookSummary {
    pub key: String,
    pub event_name: HookEventName,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginDetailsUnavailableReason {
    InstallRequiredForRemoteSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredMarketplace {
    pub name: String,
    pub path: AbsolutePathBuf,
    pub interface: Option<MarketplaceInterface>,
    pub plugins: Vec<ConfiguredMarketplacePlugin>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredMarketplacePlugin {
    pub id: String,
    pub name: String,
    pub local_version: Option<String>,
    pub installed_version: Option<String>,
    pub source: MarketplacePluginSource,
    pub policy: MarketplacePluginPolicy,
    pub interface: Option<PluginManifestInterface>,
    pub keywords: Vec<String>,
    pub manifest_fallback: Option<MarketplacePluginManifestFallback>,
    pub installed: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfiguredMarketplaceListOutcome {
    pub marketplaces: Vec<ConfiguredMarketplace>,
    pub errors: Vec<MarketplaceListError>,
}

#[derive(Debug, Clone)]
pub struct PluginMarketplaceScope {
    pub config: PluginsConfigInput,
    pub roots: Vec<AbsolutePathBuf>,
}

impl From<PluginDetail> for PluginCapabilitySummary {
    fn from(value: PluginDetail) -> Self {
        let has_skills = value.skills.iter().any(|skill| {
            !value
                .disabled_skill_paths
                .contains(&skill.path_to_skills_md)
        });
        Self {
            config_name: value.id,
            display_name: value.name,
            description: prompt_safe_plugin_description(value.description.as_deref()),
            has_skills,
            mcp_server_names: value.mcp_server_names,
            app_connector_ids: value.apps,
        }
    }
}

type FeaturedPluginIdsRefresh = OnceCell<Result<Vec<String>, Arc<RemotePluginFetchError>>>;

struct CachedRecommendations {
    mode: RecommendedPluginsMode,
    retry_after: Option<Instant>,
}

#[derive(Default)]
struct PersistedInstalledSeed {
    ticket: u64,
    payload: Option<(PathBuf, Vec<RemoteInstalledPluginSeedEntry>)>,
}

pub struct PluginsManager {
    codex_home: PathBuf,
    store: PluginStore,
    featured_plugin_ids_cache: RwLock<Option<CachedFeaturedPluginIds>>,
    featured_plugin_ids_refreshes:
        std::sync::Mutex<HashMap<(FeaturedPluginIdsCacheKey, u64), Weak<FeaturedPluginIdsRefresh>>>,
    featured_plugin_ids_cache_generation: AtomicU64,
    recommended_plugins_cache: RwLock<HashMap<RecommendedPluginsCacheKey, CachedRecommendations>>,
    recommended_plugins_refreshes:
        RwLock<HashMap<RecommendedPluginsCacheKey, Arc<OnceCell<RecommendedPluginsMode>>>>,
    recommended_plugins_cache_generation: AtomicU64,
    configured_marketplace_upgrade_state: RwLock<ConfiguredMarketplaceUpgradeState>,
    non_curated_cache_refresh_state: RwLock<NonCuratedCacheRefreshState>,
    // Keep the cache auth-independent so auth changes only need to resolve capabilities again.
    loaded_plugins_cache: RwLock<LoadedPluginsCache>,
    loaded_plugins_load_semaphore: Semaphore,
    plugin_loads_by_key: std::sync::Mutex<Vec<(PluginLoadCacheKey, Weak<tokio::sync::Mutex<()>>)>>,
    tool_suggest_metadata_cache: ToolSuggestMetadataCache,
    remote_installed_plugins_cache: RwLock<Option<Arc<[RemoteInstalledPlugin]>>>,
    remote_installed_plugins_cache_generation: AtomicU64,
    remote_installed_plugins_next_fetch: AtomicU64,
    remote_installed_plugins_accepted_fetch: AtomicU64,
    remote_installed_plugins_cache_refresh_state: RwLock<RemoteInstalledPluginsCacheRefreshState>,
    // Lock order: `remote_installed_plugins_cache` before `remote_installed_plugins_seed`.
    remote_installed_plugins_seed: RwLock<RemoteInstalledPluginsSeed>,
    // Ticket of the newest accepted observation written as a seed file.
    remote_installed_plugins_seed_persisted_fetch: Arc<std::sync::Mutex<PersistedInstalledSeed>>,
    global_remote_catalog_cache_refresh_state: RwLock<GlobalRemoteCatalogCacheRefreshState>,
    restriction_product: Option<Product>,
    auth_mode: RwLock<Option<AuthMode>>,
    analytics_events_client: RwLock<Option<AnalyticsEventsClient>>,
    plugin_telemetry_tail: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    plugin_install_source: PluginInstallSource,
}

struct LoadedPluginsCacheEntry {
    key: PluginLoadCacheKey,
    plugins: Vec<LoadedPlugin>,
    resolved_auth_mode: Option<AuthMode>,
    resolved_outcome: PluginLoadOutcome,
    plugin_skill_snapshots: PluginSkillSnapshots,
    retry_after: Option<std::time::Instant>,
}

#[derive(Default)]
struct LoadedPluginsCache {
    generation: u64,
    entries: Vec<LoadedPluginsCacheEntry>,
    skill_roots: Vec<CachedPluginSkillRoots>,
}

struct CachedPluginSkillRoots {
    key: PluginLoadCacheKey,
    auth_mode: Option<AuthMode>,
    snapshot_generation: u64,
    roots: Vec<PluginSkillRoot>,
    plugin_roots: Vec<(String, AbsolutePathBuf, Option<String>)>,
    snapshots: PluginSkillSnapshots,
}

#[derive(Clone, Debug)]
struct ConfigLayerStackIdentity(Arc<ConfigLayerStack>);

impl PartialEq for ConfigLayerStackIdentity {
    fn eq(&self, other: &Self) -> bool {
        // Independent config loads can describe the exact same layers.
        // Keep origins, requirements, and discovery context in the comparison.
        Arc::ptr_eq(&self.0, &other.0) || self.0.as_ref() == other.0.as_ref()
    }
}

impl Eq for ConfigLayerStackIdentity {}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PluginLoadCacheKey {
    config_layer_stack: ConfigLayerStackIdentity,
    remote_global_catalog_active: bool,
}

impl PluginLoadCacheKey {
    fn from_config(config: &PluginsConfigInput, remote_global_catalog_active: bool) -> Self {
        Self {
            config_layer_stack: ConfigLayerStackIdentity(Arc::clone(&config.config_layer_stack)),
            remote_global_catalog_active,
        }
    }
}

fn plugin_publication(plugin: &LoadedPlugin) -> (String, AbsolutePathBuf, Option<String>) {
    (plugin.config_name.clone(), plugin.root.clone(), plugin.installation_id.clone())
}

fn retain_first_active_plugin_mcp_server_by_name(plugins: &mut [LoadedPlugin]) -> Vec<String> {
    let mut winning_plugins = HashMap::<String, String>::new();
    let mut warnings = Vec::new();
    for plugin in plugins {
        if !plugin.is_active() {
            continue;
        }
        let plugin_config_name = plugin.config_name.clone();
        plugin.mcp_servers.retain(|server_name, _| {
            let Some(winning_plugin) = winning_plugins.get(server_name) else {
                winning_plugins.insert(server_name.clone(), plugin_config_name.clone());
                return true;
            };
            warn!(
                server = %server_name,
                winning_plugin = %winning_plugin,
                ignored_plugin = %plugin_config_name,
                "ignoring duplicate plugin MCP server name"
            );
            warnings.push(format!(
                "Plugin `{plugin_config_name}` cannot provide MCP server `{server_name}` because plugin `{winning_plugin}` already provides that name. Other plugin capabilities remain available."
            ));
            false
        });
    }
    warnings.sort();
    warnings
}

fn resolve_loaded_plugins_for_auth_mode(
    mut plugins: Vec<LoadedPlugin>,
    auth_mode: Option<AuthMode>,
) -> PluginLoadOutcome {
    for plugin in &mut plugins {
        let plugin_active = plugin.is_active();
        apply_app_mcp_routing_policy(
            &mut plugin.apps,
            &mut plugin.mcp_servers,
            auth_mode,
            plugin_active,
        );
    }
    let mut warnings = plugin_load_warnings(&plugins);
    warnings.extend(retain_first_active_plugin_mcp_server_by_name(&mut plugins));
    PluginLoadOutcome::from_plugins(plugins).with_load_warnings(warnings)
}

impl PluginsManager {
    pub fn new(codex_home: PathBuf) -> Self {
        Self::new_with_options(codex_home, Some(Product::Codex), /*auth_mode*/ None)
    }

    pub fn new_with_options(
        codex_home: PathBuf,
        restriction_product: Option<Product>,
        auth_mode: Option<AuthMode>,
    ) -> Self {
        // Product restrictions are enforced at marketplace admission time for a given CODEX_HOME:
        // listing, install, and curated refresh all consult this restriction context before new
        // plugins enter local config or cache. After admission, runtime plugin loading trusts the
        // contents of that CODEX_HOME and does not re-filter configured plugins by product, so
        // already-admitted plugins may continue exposing MCP servers/tools from shared local state.
        //
        // This assumes a single CODEX_HOME is only used by one product.
        Self {
            codex_home: codex_home.clone(),
            store: PluginStore::new(codex_home),
            featured_plugin_ids_cache: RwLock::new(None),
            featured_plugin_ids_refreshes: std::sync::Mutex::new(HashMap::new()),
            featured_plugin_ids_cache_generation: AtomicU64::new(0),
            recommended_plugins_cache: RwLock::new(HashMap::new()),
            recommended_plugins_refreshes: RwLock::new(HashMap::new()),
            recommended_plugins_cache_generation: AtomicU64::new(0),
            configured_marketplace_upgrade_state: RwLock::new(
                ConfiguredMarketplaceUpgradeState::default(),
            ),
            non_curated_cache_refresh_state: RwLock::new(NonCuratedCacheRefreshState::default()),
            loaded_plugins_cache: RwLock::new(LoadedPluginsCache::default()),
            loaded_plugins_load_semaphore: Semaphore::new(/*permits*/ 4),
            plugin_loads_by_key: std::sync::Mutex::new(Vec::new()),
            tool_suggest_metadata_cache: ToolSuggestMetadataCache::new(),
            remote_installed_plugins_cache: RwLock::new(None),
            remote_installed_plugins_cache_generation: AtomicU64::new(0),
            remote_installed_plugins_next_fetch: AtomicU64::new(0),
            remote_installed_plugins_accepted_fetch: AtomicU64::new(0),
            remote_installed_plugins_cache_refresh_state: RwLock::new(
                RemoteInstalledPluginsCacheRefreshState::default(),
            ),
            remote_installed_plugins_seed: RwLock::new(RemoteInstalledPluginsSeed::default()),
            remote_installed_plugins_seed_persisted_fetch: Arc::new(std::sync::Mutex::default()),
            global_remote_catalog_cache_refresh_state: RwLock::new(
                GlobalRemoteCatalogCacheRefreshState::default(),
            ),
            restriction_product,
            auth_mode: RwLock::new(auth_mode),
            analytics_events_client: RwLock::new(None),
            plugin_telemetry_tail: std::sync::Mutex::new(None),
            plugin_install_source: PluginInstallSource::Manual,
        }
    }

    pub fn with_plugin_install_source(mut self, source: PluginInstallSource) -> Self {
        self.plugin_install_source = source;
        self
    }

    pub fn set_auth_mode(&self, auth_mode: Option<AuthMode>) -> bool {
        let mut stored_auth_mode = match self.auth_mode.write() {
            Ok(auth_mode_guard) => auth_mode_guard,
            Err(err) => err.into_inner(),
        };
        if *stored_auth_mode == auth_mode {
            return false;
        }
        *stored_auth_mode = auth_mode;
        true
    }

    pub fn auth_mode(&self) -> Option<AuthMode> {
        match self.auth_mode.read() {
            Ok(auth_mode_guard) => *auth_mode_guard,
            Err(err) => *err.into_inner(),
        }
    }

    fn remote_global_catalog_active(&self, config: &PluginsConfigInput) -> bool {
        config.remote_plugin_enabled && self.auth_mode().is_some_and(AuthMode::uses_codex_backend)
    }

    pub fn set_analytics_events_client(&self, analytics_events_client: AnalyticsEventsClient) {
        let mut stored_client = match self.analytics_events_client.write() {
            Ok(client_guard) => client_guard,
            Err(err) => err.into_inner(),
        };
        *stored_client = Some(analytics_events_client);
    }

    fn restriction_product_matches(&self, products: Option<&[Product]>) -> bool {
        match products {
            None => true,
            Some([]) => false,
            Some(products) => self
                .restriction_product
                .is_some_and(|product| product.matches_product_restriction(products)),
        }
    }

    pub async fn plugins_for_config(&self, config: &PluginsConfigInput) -> PluginLoadOutcome {
        self.plugins_for_config_with_force_reload(config, /*force_reload*/ false)
            .await
    }

    /// Returns skill snapshots parsed while loading the matching plugin cache entry.
    pub fn plugin_skill_snapshots_for_config(
        &self,
        config: &PluginsConfigInput,
    ) -> Option<PluginSkillSnapshots> {
        if !config.plugins_enabled {
            return None;
        }
        let key =
            PluginLoadCacheKey::from_config(config, self.remote_global_catalog_active(config));
        // Even a retained clone rejects stale roots when SkillsService consumes it.
        // Returning None here would lose that fence and let old roots be reparsed
        // under their previous namespace after a publication raced this lookup.
        self.loaded_plugins_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .iter()
            .find(|cached| cached.key == key
                && cached.retry_after.is_none_or(|deadline| Instant::now() < deadline))
            .map(|cached| cached.plugin_skill_snapshots.clone())
    }

    #[instrument(
        name = "plugins_for_config",
        level = "info",
        skip_all,
        fields(
            otel.name = "plugins_for_config",
            force_reload,
            plugins_enabled = config.plugins_enabled
        )
    )]
    pub(crate) async fn plugins_for_config_with_force_reload(
        &self,
        config: &PluginsConfigInput,
        force_reload: bool,
    ) -> PluginLoadOutcome {
        if !config.plugins_enabled {
            return PluginLoadOutcome::default();
        }

        let remote_global_catalog_active = self.remote_global_catalog_active(config);
        let cache_key = PluginLoadCacheKey::from_config(config, remote_global_catalog_active);
        let _read_leases = if !force_reload {
            self.invalidate_changed_plugin_roots(&cache_key).await
        } else { Vec::new() };
        if !force_reload && let Some(outcome) = self.cached_plugin_outcome(&cache_key) {
            return outcome;
        }
        drop(_read_leases);

        let load = self.plugin_load_for_key(&cache_key);
        let _key_permit = load.lock().await;
        let Ok(_load_permit) = self.loaded_plugins_load_semaphore.acquire().await else {
            warn!("plugin load semaphore closed");
            return PluginLoadOutcome::default();
        };
        let _read_leases = if !force_reload {
            self.invalidate_changed_plugin_roots(&cache_key).await
        } else { Vec::new() };
        if !force_reload && let Some(outcome) = self.cached_plugin_outcome(&cache_key) {
            return outcome;
        }
        drop(_read_leases);
        let cache_generation = self.loaded_plugins_cache_generation();
        let plugin_skill_snapshots = PluginSkillSnapshots::for_plugin_load();
        let plugins = load_plugins_from_layer_stack(
            &config.config_layer_stack,
            self.remote_installed_plugin_configs().await,
            &self.store,
            Some(&plugin_skill_snapshots),
            self.restriction_product,
            remote_global_catalog_active,
        )
        .await;
        let loaded = match plugins {
            Ok(loaded) => loaded,
            Err(warning) => return PluginLoadOutcome::default().with_load_warnings(vec![warning]),
        };
        let plugins = loaded.plugins;
        let resolved_auth_mode = self.auth_mode();
        let outcome = resolve_loaded_plugins_for_auth_mode(plugins.clone(), resolved_auth_mode);
        self.cache_loaded_plugins_if_current(
            cache_generation,
            cache_key,
            plugins,
            resolved_auth_mode,
            outcome.clone(),
            plugin_skill_snapshots,
            loaded.retryable_failure,
        );
        outcome
    }

    fn resolve_loaded_plugins_for_auth(&self, plugins: Vec<LoadedPlugin>) -> PluginLoadOutcome {
        resolve_loaded_plugins_for_auth_mode(plugins, self.auth_mode())
    }

    pub fn clear_cache(&self) {
        self.clear_loaded_plugins_cache();
        self.clear_featured_plugin_ids_cache();
    }

    fn clear_featured_plugin_ids_cache(&self) {
        let mut featured_plugin_ids_cache = match self.featured_plugin_ids_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        self.featured_plugin_ids_cache_generation.fetch_add(1, Ordering::AcqRel);
        *featured_plugin_ids_cache = None;
    }

    pub fn clear_recommended_plugins_cache(&self) {
        let generation = self
            .recommended_plugins_cache_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let mut refreshes = match self.recommended_plugins_refreshes.write() {
            Ok(refreshes) => refreshes,
            Err(err) => err.into_inner(),
        };
        if self
            .recommended_plugins_cache_generation
            .load(Ordering::Acquire)
            != generation
        {
            return;
        }
        refreshes.clear();
        let mut cache = match self.recommended_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if self
            .recommended_plugins_cache_generation
            .load(Ordering::Acquire)
            == generation
        {
            cache.clear();
        }
    }

    /// Invalidates remote plugin state derived from the current authenticated account.
    ///
    /// The generation changes prevent requests started for the previous account from publishing
    /// after the caches have been cleared.
    pub fn invalidate_account_scoped_remote_plugin_caches(&self) -> bool {
        self.clear_featured_plugin_ids_cache();
        self.clear_recommended_plugins_cache();
        self.clear_remote_installed_plugins_cache()
    }

    fn clear_loaded_plugins_cache(&self) {
        self.tool_suggest_metadata_cache.clear();
        let mut cache = match self.loaded_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        cache.generation = cache.generation.wrapping_add(1);
        cache.entries.clear();
        cache.skill_roots.clear();
    }

    fn clear_caches_after_marketplace_source_refresh(
        &self,
        installed_plugin_cache_refreshed: bool,
        on_effective_plugins_changed: Option<&EffectivePluginsChangedNotifier>,
    ) {
        if installed_plugin_cache_refreshed {
            self.publish_installed_plugin_cache_refresh(on_effective_plugins_changed);
        } else {
            self.tool_suggest_metadata_cache.clear();
        }
    }

    /// Publishes a background rewrite of installed plugin roots. Besides this manager's caches,
    /// the host derives config, skills, and running MCP servers from those roots.
    fn publish_installed_plugin_cache_refresh(
        &self,
        on_effective_plugins_changed: Option<&EffectivePluginsChangedNotifier>,
    ) {
        self.clear_loaded_plugins_cache();
        if let Some(on_effective_plugins_changed) = on_effective_plugins_changed {
            on_effective_plugins_changed.notify();
        }
    }

    /// Load plugins for a config layer stack without touching the plugins cache.
    pub async fn plugins_for_layer_stack(
        &self,
        config_layer_stack: &ConfigLayerStack,
        config: &PluginsConfigInput,
    ) -> PluginLoadOutcome {
        self.plugins_for_layer_stack_with_skill_snapshots(config_layer_stack, config, None)
            .await
    }

    async fn plugins_for_layer_stack_with_skill_snapshots(
        &self,
        config_layer_stack: &ConfigLayerStack,
        config: &PluginsConfigInput,
        plugin_skill_snapshots: Option<&PluginSkillSnapshots>,
    ) -> PluginLoadOutcome {
        if !config.plugins_enabled {
            return PluginLoadOutcome::default();
        }
        let plugins = load_plugins_from_layer_stack(
            config_layer_stack,
            self.remote_installed_plugin_configs().await,
            &self.store,
            plugin_skill_snapshots,
            self.restriction_product,
            self.remote_global_catalog_active(config),
        )
        .await;
        match plugins {
            Ok(loaded) => self.resolve_loaded_plugins_for_auth(loaded.plugins),
            Err(warning) => PluginLoadOutcome::default().with_load_warnings(vec![warning]),
        }
    }

    /// Resolve plugin hooks for a config layer stack without loading other plugin capabilities.
    pub async fn plugin_hooks_for_layer_stack(
        &self,
        config_layer_stack: &ConfigLayerStack,
        config: &PluginsConfigInput,
    ) -> PluginHookLoadOutcome {
        if !config.plugins_enabled {
            return PluginHookLoadOutcome::default();
        }
        load_plugin_hooks_from_layer_stack(
            config_layer_stack,
            self.remote_installed_plugin_configs().await,
            &self.store,
            self.remote_global_catalog_active(config),
        )
        .await
    }

    /// Resolve plugin skill roots for a config layer stack without touching the plugins cache.
    pub async fn effective_skill_roots_for_layer_stack(
        &self,
        config_layer_stack: &ConfigLayerStack,
        config: &PluginsConfigInput,
    ) -> Vec<PluginSkillRoot> {
        if !config.plugins_enabled {
            return Vec::new();
        }
        let loaded = load_plugin_skill_roots_from_layer_stack(
            config_layer_stack,
            self.remote_installed_plugin_configs().await,
            &self.store,
            /*plugin_skill_snapshots*/ None,
            self.restriction_product,
            self.remote_global_catalog_active(config),
        ).await;
        match loaded {
            Ok(loaded) => self.resolve_loaded_plugins_for_auth(loaded.plugins).effective_plugin_skill_roots(),
            Err(_) => Vec::new(),
        }
    }

    /// Reuse discovery only within the caller's observed skills generation.
    /// Keep per-cwd roots separate from the main config's capability cache.
    pub async fn effective_skill_roots_with_snapshots_for_layer_stack(
        &self,
        config_layer_stack: &ConfigLayerStack,
        config: &PluginsConfigInput,
        snapshot_generation: Option<u64>,
    ) -> (Vec<PluginSkillRoot>, Option<PluginSkillSnapshots>) {
        if !config.plugins_enabled {
            return (Vec::new(), None);
        }
        let remote_global_catalog_active = self.remote_global_catalog_active(config);
        let key = PluginLoadCacheKey {
            config_layer_stack: ConfigLayerStackIdentity(Arc::new(config_layer_stack.clone())),
            remote_global_catalog_active,
        };
        let _read_leases = self.invalidate_changed_plugin_roots(&key).await;
        if let Some(cached) = self.cached_skill_roots(&key, snapshot_generation) {
            return cached;
        }
        drop(_read_leases);
        let load = self.plugin_load_for_key(&key);
        let _key_permit = load.lock().await;
        let Ok(_permit) = self.loaded_plugins_load_semaphore.acquire().await else {
            warn!("plugin load semaphore closed");
            return (Vec::new(), None);
        };
        let _read_leases = self.invalidate_changed_plugin_roots(&key).await;
        if let Some(cached) = self.cached_skill_roots(&key, snapshot_generation) {
            return cached;
        }
        drop(_read_leases);
        let generation = self.loaded_plugins_cache_generation();
        let snapshots = PluginSkillSnapshots::for_plugin_load();
        let loaded = match load_plugin_skill_roots_from_layer_stack(
            config_layer_stack,
            self.remote_installed_plugin_configs().await,
            &self.store,
            Some(&snapshots),
            self.restriction_product,
            remote_global_catalog_active,
        ).await {
            Ok(loaded) => loaded,
            Err(_) => return (Vec::new(), Some(snapshots)),
        };
        let retryable = loaded.retryable_failure
            || snapshots.had_retryable_read_failures()
            || loaded.plugins.iter().any(|plugin| plugin.error.is_some());
        let auth_mode = self.auth_mode();
        let plugin_roots = loaded.plugins.iter().map(plugin_publication).collect();
        let roots = resolve_loaded_plugins_for_auth_mode(loaded.plugins, auth_mode)
            .effective_plugin_skill_roots();
        if !retryable && let Some(snapshot_generation) = snapshot_generation {
            let mut cache = self.loaded_plugins_cache.write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.generation == generation {
                cache.skill_roots.retain(|entry| entry.key != key);
                // A multi-cwd client must not grow discovery state indefinitely.
                if cache.skill_roots.len() >= 16 {
                    cache.skill_roots.remove(0);
                }
                cache.skill_roots.push(CachedPluginSkillRoots {
                    key, auth_mode, snapshot_generation,
                    roots: roots.clone(), plugin_roots, snapshots: snapshots.clone(),
                });
            }
        }
        (roots, Some(snapshots))
    }

    async fn invalidate_changed_plugin_roots(
        &self,
        key: &PluginLoadCacheKey,
    ) -> Vec<crate::store::PluginReadLease> {
        let plugin_roots = {
            let cache = self.loaded_plugins_cache.read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.entries.iter().filter(|entry| entry.key == *key)
                .flat_map(|entry| entry.plugins.iter().map(plugin_publication))
                .chain(cache.skill_roots.iter().filter(|entry| entry.key == *key)
                    .flat_map(|entry| entry.plugin_roots.iter().cloned()))
                .collect::<HashSet<_>>()
        };
        if plugin_roots.is_empty() {
            return Vec::new();
        }
        // Reobserve every publication, holding successful read leases through
        // the cache lookup. Distinct observations of the same plugin can disagree.
        let store = self.store.clone();
        let observations = plugin_roots.clone();
        let (leases, stale) = tokio::task::spawn_blocking(move || {
            let mut leases = Vec::new();
            let mut stale = HashSet::new();
            for observation in observations {
                let (name, root, identity) = &observation;
                let current = PluginId::parse(name)
                    .ok()
                    .and_then(|id| store.read_plugin(&id).ok().filter(|current|
                        current.root.clone().unwrap_or_else(|| store.plugin_base_root(&id)) == *root
                            && current.installation_id == *identity));
                if let Some(current) = current {
                    leases.push(current);
                } else {
                    stale.insert(observation);
                }
            }
            (leases, stale)
        }).await.unwrap_or_else(|_| (Vec::new(), plugin_roots));
        if !stale.is_empty() {
            let mut cache = self.loaded_plugins_cache.write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Fence in-flight loads that may have read the retired publication.
            cache.generation = cache.generation.wrapping_add(1);
            cache.entries.retain(|entry| !entry.plugins.iter()
                .any(|plugin| stale.contains(&plugin_publication(plugin))));
            cache.skill_roots.retain(|entry| !entry.plugin_roots.iter()
                .any(|publication| stale.contains(publication)));
            drop(cache);
            for (name, root, _) in &stale {
                self.tool_suggest_metadata_cache.invalidate_local_publication(name, root.as_path());
            }
        }
        leases
    }

    fn cached_skill_roots(
        &self,
        key: &PluginLoadCacheKey,
        snapshot_generation: Option<u64>,
    ) -> Option<(Vec<PluginSkillRoot>, Option<PluginSkillSnapshots>)> {
        let snapshot_generation = snapshot_generation?;
        let auth_mode = self.auth_mode();
        let cache = self.loaded_plugins_cache.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.skill_roots.iter().find(|entry| entry.key == *key
            && entry.snapshot_generation == snapshot_generation && entry.auth_mode == auth_mode)
            .map(|entry| (entry.roots.clone(), Some(entry.snapshots.clone())))
    }

    fn cached_plugin_outcome(&self, key: &PluginLoadCacheKey) -> Option<PluginLoadOutcome> {
        let auth_mode = self.auth_mode();
        {
            let cache = self
                .loaded_plugins_cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cached = cache.entries.iter().find(|cached| cached.key == *key
                && cached.retry_after.is_none_or(|deadline| std::time::Instant::now() < deadline))?;
            if cached.resolved_auth_mode == auth_mode {
                return Some(cached.resolved_outcome.clone());
            }
        }
        let mut cache = self
            .loaded_plugins_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cached = cache.entries.iter_mut().find(|cached| cached.key == *key
            && cached.retry_after.is_none_or(|deadline| std::time::Instant::now() < deadline))?;
        if cached.resolved_auth_mode != auth_mode {
            cached.resolved_outcome =
                resolve_loaded_plugins_for_auth_mode(cached.plugins.clone(), auth_mode);
            cached.resolved_auth_mode = auth_mode;
        }
        Some(cached.resolved_outcome.clone())
    }

    fn plugin_load_for_key(&self, key: &PluginLoadCacheKey) -> Arc<tokio::sync::Mutex<()>> {
        let mut loads = self.plugin_loads_by_key.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loads.retain(|(_, load)| load.strong_count() != 0);
        if let Some(load) = loads.iter().find_map(|(current, load)| {
            (current == key).then(|| load.upgrade()).flatten()
        }) {
            return load;
        }
        let load = Arc::new(tokio::sync::Mutex::new(()));
        loads.push((key.clone(), Arc::downgrade(&load)));
        load
    }

    fn loaded_plugins_cache_generation(&self) -> u64 {
        match self.loaded_plugins_cache.read() {
            Ok(cache) => cache.generation,
            Err(err) => err.into_inner().generation,
        }
    }

    fn cache_loaded_plugins_if_current(
        &self,
        generation: u64,
        key: PluginLoadCacheKey,
        plugins: Vec<LoadedPlugin>,
        resolved_auth_mode: Option<AuthMode>,
        resolved_outcome: PluginLoadOutcome,
        plugin_skill_snapshots: PluginSkillSnapshots,
        retryable_failure: bool,
    ) {
        let mut cache = match self.loaded_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if cache.generation == generation {
            let retry_after = (retryable_failure || plugin_skill_snapshots.had_retryable_read_failures()
                || plugins.iter().any(|plugin| plugin.error.is_some()))
            .then(|| std::time::Instant::now() + std::time::Duration::from_secs(30));
            cache.entries.retain(|cached| cached.key != key);
            if cache.entries.len() >= 4 {
                cache.entries.remove(0);
            }
            cache.entries.push(LoadedPluginsCacheEntry {
                key,
                plugins,
                resolved_auth_mode,
                resolved_outcome,
                plugin_skill_snapshots,
                retry_after,
            });
        }
    }

    async fn remote_installed_plugin_configs(&self) -> HashMap<String, PluginConfig> {
        loop {
            let plugins = self
                .remote_installed_plugins_cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let plugins = match plugins {
                // No observation accepted yet: the startup seed, if any, stands in.
                None => match self.remote_installed_plugin_seed_configs().await {
                    Some(configs) => return configs,
                    None => continue,
                },
                Some(plugins) if plugins.is_empty() => return HashMap::new(),
                Some(plugins) => plugins,
            };
            let snapshot = Arc::clone(&plugins);
            let store = self.store.clone();
            let dispatcher = tracing::dispatcher::get_default(Clone::clone);
            let span = tracing::Span::current();
            let configs = tokio::task::spawn_blocking(move || {
                tracing::dispatcher::with_default(&dispatcher, || {
                    span.in_scope(|| remote_installed_plugins_to_config(&snapshot, &store))
                })
            })
            .await
            .expect("remote installed plugin projection task failed");

            // A refresh or clear may win while we inspect the bundle directories.
            // Discard a replaced snapshot without changing the cache's generation or tickets.
            let cache = self
                .remote_installed_plugins_cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &plugins))
            {
                return configs;
            }
        }
    }

    /// Projects the startup seed while no observation is cached. `None` means the
    /// cache or the seed changed meanwhile and the caller must read both again.
    async fn remote_installed_plugin_seed_configs(&self) -> Option<HashMap<String, PluginConfig>> {
        let generation = self
            .remote_installed_plugins_cache_generation
            .load(Ordering::Acquire);
        let seed = self
            .remote_installed_plugins_seed
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let plugins = match seed {
            RemoteInstalledPluginsSeed::Pending {
                generation: seed_generation,
                path,
            } if seed_generation == generation => {
                let dispatcher = tracing::dispatcher::get_default(Clone::clone);
                let span = tracing::Span::current();
                let loaded = match tokio::task::spawn_blocking(move || {
                    tracing::dispatcher::with_default(&dispatcher, || {
                        span.in_scope(|| crate::remote::load_remote_installed_plugins_seed(&path))
                    })
                })
                .await
                {
                    Ok(plugins) => plugins.unwrap_or_default(),
                    Err(err) => {
                        warn!("remote installed plugins seed read task failed: {err}");
                        Vec::new()
                    }
                };
                // Publish only if no observation, clear, or concurrent read won meanwhile.
                let mut seed = self
                    .remote_installed_plugins_seed
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if matches!(
                    &*seed,
                    RemoteInstalledPluginsSeed::Pending { generation, .. }
                        if *generation == seed_generation
                ) {
                    *seed = RemoteInstalledPluginsSeed::Loaded {
                        generation: seed_generation,
                        plugins: loaded.into(),
                    };
                }
                return None;
            }
            RemoteInstalledPluginsSeed::Loaded {
                generation: seed_generation,
                plugins,
            } if seed_generation == generation && !plugins.is_empty() => plugins,
            _ => return Some(HashMap::new()),
        };

        let snapshot = Arc::clone(&plugins);
        let store = self.store.clone();
        let dispatcher = tracing::dispatcher::get_default(Clone::clone);
        let span = tracing::Span::current();
        let configs = match tokio::task::spawn_blocking(move || {
            tracing::dispatcher::with_default(&dispatcher, || {
                span.in_scope(|| remote_installed_plugin_seed_to_config(&snapshot, &store))
            })
        })
        .await
        {
            Ok(configs) => configs,
            Err(err) => {
                warn!("remote installed plugins seed projection task failed: {err}");
                return Some(HashMap::new());
            }
        };

        // Same check as the cached path: an accepted observation, a clear, or an
        // account change may have won while we inspected the bundle directories.
        let cache = self
            .remote_installed_plugins_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seed = self
            .remote_installed_plugins_seed
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = cache.is_none()
            && self
                .remote_installed_plugins_cache_generation
                .load(Ordering::Acquire)
                == generation
            && matches!(
                &*seed,
                RemoteInstalledPluginsSeed::Loaded {
                    generation: seed_generation,
                    plugins: loaded,
                } if *seed_generation == generation && Arc::ptr_eq(loaded, &plugins)
            );
        current.then_some(configs)
    }

    /// Arms the startup seed for the account that plugin startup observes, unless
    /// an observation is already cached or a seed is armed.
    fn arm_remote_installed_plugins_seed(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) {
        let Some(path) = crate::remote::remote_installed_plugins_seed_path(
            self.codex_home.as_path(),
            &config.chatgpt_base_url,
            auth,
        ) else {
            return;
        };
        let cache = self
            .remote_installed_plugins_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.is_some() {
            return;
        }
        let mut seed = self
            .remote_installed_plugins_seed
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(&*seed, RemoteInstalledPluginsSeed::Inactive) {
            *seed = RemoteInstalledPluginsSeed::Pending {
                generation: self
                    .remote_installed_plugins_cache_generation
                    .load(Ordering::Acquire),
                path,
            };
        }
    }

    /// Retires the startup seed and returns the set it may have published in
    /// place of an absent cache. Call with the cache write lock held.
    fn retire_remote_installed_plugins_seed(
        &self,
    ) -> Option<Arc<[RemoteInstalledPluginSeedEntry]>> {
        let mut seed = self
            .remote_installed_plugins_seed
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match std::mem::take(&mut *seed) {
            RemoteInstalledPluginsSeed::Loaded { plugins, .. } if !plugins.is_empty() => {
                Some(plugins)
            }
            _ => None,
        }
    }

    /// Records an accepted observation as its account's next startup seed, off the
    /// caller's path. The newest accepted ticket wins regardless of write order.
    fn persist_remote_installed_plugins_seed(
        &self,
        chatgpt_base_url: &str,
        auth: Option<&CodexAuth>,
        ticket: u64,
        plugins: Vec<RemoteInstalledPluginSeedEntry>,
    ) {
        let Some(path) = crate::remote::remote_installed_plugins_seed_path(
            self.codex_home.as_path(),
            chatgpt_base_url,
            auth,
        ) else {
            return;
        };
        let persisted_fetch = Arc::clone(&self.remote_installed_plugins_seed_persisted_fetch);
        let dispatcher = tracing::dispatcher::get_default(Clone::clone);
        let span = tracing::Span::current();
        drop(tokio::task::spawn_blocking(move || {
            tracing::dispatcher::with_default(&dispatcher, || {
                span.in_scope(|| {
                    let mut persisted_fetch = persisted_fetch
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if ticket < persisted_fetch.ticket {
                        return;
                    }
                    if persisted_fetch.payload.as_ref().is_some_and(|(written_path, written_plugins)|
                        *written_path == path && *written_plugins == plugins
                    ) && crate::remote::load_remote_installed_plugins_seed(&path).as_deref()
                        == Some(plugins.as_slice())
                    {
                        persisted_fetch.ticket = ticket;
                        return;
                    }
                    match crate::remote::write_remote_installed_plugins_seed(&path, &plugins) {
                        Ok(()) => {
                            persisted_fetch.ticket = ticket;
                            persisted_fetch.payload = Some((path, plugins));
                        }
                        Err(err) => warn!(
                            seed_path = %path.display(),
                            "failed to persist remote installed plugins seed: {err}"
                        ),
                    }
                })
            })
        }));
    }

    fn cached_remote_plugin_id(&self, plugin_id: &PluginId) -> Option<String> {
        let cache = self.remote_installed_plugins_cache.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.as_ref()?.iter().find_map(|plugin| {
            (plugin.name == plugin_id.plugin_name()
                && plugin.marketplace_name == plugin_id.marketplace_name())
                .then(|| plugin.id.clone())
        })
    }

    fn remote_plugin_id_for(&self, plugin_id: &PluginId) -> Option<String> {
        let cached_remote_plugin_id = self.cached_remote_plugin_id(plugin_id);
        if cached_remote_plugin_id.is_some() {
            return cached_remote_plugin_id;
        }

        match self.store.committed_remote_plugin_id(plugin_id) {
            Ok(remote_plugin_id) => remote_plugin_id,
            Err(err) => {
                tracing::warn!(
                    plugin_id = %plugin_id.as_key(),
                    error = %err,
                    "failed to read persisted remote plugin identity"
                );
                None
            }
        }
    }

    async fn installed_plugin_root(&self, plugin_id: &PluginId) -> Option<AbsolutePathBuf> {
        let store = self.store.clone();
        let plugin_id = plugin_id.clone();
        match tokio::task::spawn_blocking(move || store.active_plugin_root(&plugin_id)).await {
            Ok(root) => root,
            Err(err) => {
                warn!(error = %err, "failed to inspect installed plugin root");
                None
            }
        }
    }

    pub async fn telemetry_metadata_for_installed_plugin(
        &self,
        plugin_id: &PluginId,
    ) -> PluginTelemetryMetadata {
        let mut metadata = self.telemetry_metadata_for_plugin_id_async(plugin_id).await;
        metadata.capability_summary = match self.installed_plugin_root(plugin_id).await {
            Some(plugin_root) => plugin_capability_summary_from_root(plugin_id, &plugin_root).await,
            None => None,
        };
        metadata
    }

    async fn telemetry_metadata_for_plugin_id_async(
        &self,
        plugin_id: &PluginId,
    ) -> PluginTelemetryMetadata {
        let cached_remote_plugin_id = self.cached_remote_plugin_id(plugin_id);
        let remote_plugin_id = if cached_remote_plugin_id.is_some() {
            cached_remote_plugin_id
        } else {
            let store = self.store.clone();
            let lookup_plugin_id = plugin_id.clone();
            match tokio::task::spawn_blocking(move || store.committed_remote_plugin_id(&lookup_plugin_id))
                .await
            {
                Ok(Ok(id)) => id,
                Ok(Err(err)) => {
                    warn!(plugin_id = %plugin_id.as_key(), error = %err, "failed to read persisted remote plugin identity");
                    None
                }
                Err(err) => {
                    warn!(plugin_id = %plugin_id.as_key(), error = %err, "failed to inspect persisted remote plugin identity");
                    None
                }
            }
        };
        PluginTelemetryMetadata {
            plugin_id: Some(plugin_id.clone()),
            remote_plugin_id,
            capability_summary: None,
        }
    }

    pub async fn telemetry_metadata_for_installed_plugin_with_remote_id(
        &self,
        plugin_id: &PluginId,
        remote_plugin_id: &str,
    ) -> PluginTelemetryMetadata {
        let mut metadata = PluginTelemetryMetadata {
            plugin_id: Some(plugin_id.clone()),
            remote_plugin_id: Some(remote_plugin_id.to_string()),
            capability_summary: None,
        };
        metadata.capability_summary = match self.installed_plugin_root(plugin_id).await {
            Some(plugin_root) => plugin_capability_summary_from_root(plugin_id, &plugin_root).await,
            None => None,
        };
        metadata
    }

    pub fn telemetry_metadata_for_plugin_id(
        &self,
        plugin_id: &PluginId,
    ) -> PluginTelemetryMetadata {
        PluginTelemetryMetadata {
            plugin_id: Some(plugin_id.clone()),
            remote_plugin_id: self.remote_plugin_id_for(plugin_id),
            capability_summary: None,
        }
    }

    pub fn telemetry_metadata_for_plugin_id_with_remote_id(
        &self,
        plugin_id: &PluginId,
        remote_plugin_id: &str,
    ) -> PluginTelemetryMetadata {
        PluginTelemetryMetadata {
            remote_plugin_id: Some(remote_plugin_id.to_string()),
            plugin_id: Some(plugin_id.clone()),
            capability_summary: None,
        }
    }

    pub fn telemetry_metadata_for_capability_summary(
        &self,
        summary: &PluginCapabilitySummary,
    ) -> Option<PluginTelemetryMetadata> {
        let plugin_id = PluginId::parse(&summary.config_name).ok()?;
        Some(PluginTelemetryMetadata {
            remote_plugin_id: self.remote_plugin_id_for(&plugin_id),
            plugin_id: Some(plugin_id),
            capability_summary: Some(summary.clone()),
        })
    }

    pub fn build_remote_installed_plugin_marketplaces_from_cache(
        &self,
        visible_marketplaces: &[&str],
    ) -> Option<Vec<crate::remote::RemoteMarketplace>> {
        let plugins = self.remote_installed_plugins_at_observation(None, None)?;
        Some(crate::remote::group_remote_installed_plugins_by_marketplaces(
            &plugins,
            visible_marketplaces,
        ))
    }

    fn remote_installed_plugins_at_observation(
        &self,
        generation: Option<u64>,
        ticket: Option<u64>,
    ) -> Option<Arc<[RemoteInstalledPlugin]>> {
        let cache = self
            .remote_installed_plugins_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if generation.is_some_and(|generation| {
            self.remote_installed_plugins_cache_generation.load(Ordering::Acquire) != generation
        }) || ticket.is_some_and(|ticket| {
            self.remote_installed_plugins_accepted_fetch.load(Ordering::Acquire) != ticket
        }) {
            return None;
        }
        cache.clone()
    }

    pub(crate) async fn remote_installed_plugin_marketplaces_for_suggestions(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
        visible_marketplaces: &[&str],
    ) -> Option<Vec<crate::remote::RemoteMarketplace>> {
        let plugins = self.remote_installed_plugins_for_suggestions(config, auth).await?;
        Some(crate::remote::group_remote_installed_plugins_by_marketplaces(
            &plugins,
            visible_marketplaces,
        ))
    }

    /// Cold tool suggestions need a complete installed inventory to exclude
    /// already installed plugins. Join the account's refresh rather than
    /// treating a missing observation as empty or starting a parallel GET.
    async fn remote_installed_plugins_for_suggestions(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) -> Option<Arc<[RemoteInstalledPlugin]>> {
        let auth = auth.filter(|auth| auth.uses_codex_backend())?;
        if !config.plugins_enabled
            || !config.remote_plugin_enabled
            || auth.get_account_id().is_none_or(|id| id.is_empty())
        {
            return None;
        }

        let generation = self.remote_installed_plugins_cache_generation.load(Ordering::Acquire);
        if let Some(plugins) = self.remote_installed_plugins_at_observation(Some(generation), None) {
            return Some(plugins);
        }

        let ticket = if let Some(mut completion) =
            self.enqueue_missing_remote_installed_plugins(config, auth, generation)
        {
            // This bounds the caller's wait, including queue time. The refresh
            // continues under its existing owner if the caller stops waiting.
            tokio::time::timeout(
                crate::remote::REMOTE_INSTALLED_PLUGIN_INVENTORY_TIMEOUT,
                completion.changed(),
            )
            .await
            .ok()?
            .ok()?;
            // Do not consume a different request's published result if this
            // observation has since been superseded within the same generation.
            Some((*completion.borrow())?)
        } else {
            // Admission found the cache filled or the generation invalidated.
            None
        };
        self.remote_installed_plugins_at_observation(Some(generation), ticket)
    }

    fn enqueue_missing_remote_installed_plugins(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: &CodexAuth,
        generation: u64,
    ) -> Option<watch::Receiver<Option<u64>>> {
        self.enqueue_remote_installed_plugins_cache_refresh(
            RemoteInstalledPluginsCacheRefreshRequest {
                service_config: remote_plugin_service_config(config),
                auth: Some(auth.clone()),
                generation,
                notify: RemoteInstalledPluginsCacheRefreshNotify::IfCacheChanged,
                on_effective_plugins_changed: None,
            },
            /*only_if_missing*/ true,
        )
    }

    pub async fn cached_global_remote_discoverable_plugins_for_config(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) -> Vec<crate::remote::RemoteDiscoverablePlugin> {
        if !config.plugins_enabled || !config.remote_plugin_enabled {
            return Vec::new();
        }
        let Some(auth) = auth.filter(|auth| auth.uses_codex_backend()) else {
            return Vec::new();
        };
        let Some(account_id) = auth.get_account_id() else {
            return Vec::new();
        };
        if account_id.is_empty() {
            return Vec::new();
        }

        crate::remote::cached_global_remote_discoverable_plugins(
            self.codex_home.as_path(),
            &remote_plugin_service_config(config),
            auth,
        )
        .await
    }

    pub async fn build_and_cache_remote_installed_plugin_marketplaces(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
        visible_marketplaces: &[&str],
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) -> Result<crate::remote::RemoteMarketplaceListOutcome, RemotePluginCatalogError> {
        let generation = self
            .remote_installed_plugins_cache_generation
            .load(Ordering::Acquire);
        let ticket = self.begin_remote_installed_plugins_fetch();
        let (plugins, failures) = crate::remote::fetch_remote_installed_plugins_partial(
            &remote_plugin_service_config(config),
            auth,
        )
        .await?;
        if !failures.is_empty() {
            // Never let a partial observation mutate the complete account
            // inventory, its persisted seed, or effective plugin state. Honor
            // the same observation fence before returning it to this caller.
            let cache = self
                .remote_installed_plugins_cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(current) = cache.as_ref() {
                return Ok(crate::remote::RemoteMarketplaceListOutcome {
                    marketplaces: crate::remote::group_remote_installed_plugins_by_marketplaces(
                        current,
                        visible_marketplaces,
                    ),
                    ..Default::default()
                });
            }
            if self.remote_installed_plugins_cache_generation.load(Ordering::Acquire) != generation
                || ticket < self.remote_installed_plugins_accepted_fetch.load(Ordering::Acquire)
            {
                return Ok(crate::remote::RemoteMarketplaceListOutcome::default());
            }
            return Ok(crate::remote::RemoteMarketplaceListOutcome {
                marketplaces: crate::remote::group_remote_installed_plugins_by_marketplaces(
                    &plugins,
                    visible_marketplaces,
                ),
                failures,
                ..Default::default()
            });
        }
        let seed = crate::remote::remote_installed_plugins_seed_entries(&plugins);
        let Some(changed) =
            self.write_remote_installed_plugins_cache_if_generation(plugins, generation, ticket)
        else {
            return Ok(crate::remote::RemoteMarketplaceListOutcome {
                marketplaces: self
                    .build_remote_installed_plugin_marketplaces_from_cache(visible_marketplaces)
                    .unwrap_or_default(),
                ..Default::default()
            });
        };
        if changed && let Some(on_effective_plugins_changed) = on_effective_plugins_changed {
            on_effective_plugins_changed();
        }
        self.persist_remote_installed_plugins_seed(&config.chatgpt_base_url, auth, ticket, seed);
        Ok(crate::remote::RemoteMarketplaceListOutcome {
            marketplaces: self
                .build_remote_installed_plugin_marketplaces_from_cache(visible_marketplaces)
                .unwrap_or_default(),
            ..Default::default()
        })
    }

    fn begin_remote_installed_plugins_fetch(&self) -> u64 {
        self.remote_installed_plugins_next_fetch
            .fetch_add(1, Ordering::AcqRel)
            + 1
    }

    fn fence_remote_installed_plugins_fetches(&self, generation: u64) -> bool {
        let _cache = self
            .remote_installed_plugins_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self
            .remote_installed_plugins_cache_generation
            .load(Ordering::Acquire)
            != generation
        {
            return false;
        }
        let ticket = self.begin_remote_installed_plugins_fetch();
        self.remote_installed_plugins_accepted_fetch
            .store(ticket, Ordering::Release);
        true
    }

    fn write_remote_installed_plugins_cache_if_generation(
        &self,
        plugins: Vec<RemoteInstalledPlugin>,
        generation: u64,
        ticket: u64,
    ) -> Option<bool> {
        let mut cache = match self.remote_installed_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if self
            .remote_installed_plugins_cache_generation
            .load(Ordering::Acquire)
            != generation
            || ticket
                < self
                    .remote_installed_plugins_accepted_fetch
                    .load(Ordering::Acquire)
        {
            return None;
        }
        // Even an equal observation supersedes older in-flight responses.
        self.remote_installed_plugins_accepted_fetch
            .store(ticket, Ordering::Release);
        // The first accepted observation replaces the startup seed.
        let seed = if cache.is_none() {
            self.retire_remote_installed_plugins_seed()
        } else {
            None
        };
        match cache.as_deref() {
            Some(cache) if cache == plugins.as_slice() => return Some(false),
            // Before the first observation, loaded plugins saw the startup seed's
            // set if one stood in, else none: an absent cache and an empty one
            // yield the same effective plugin set (remote_installed_plugin_configs
            // is empty for both). A first fetch that matches records the
            // observation without invalidating loaded plugins or notifying an
            // effective change. Readers that distinguish an absent cache from an
            // empty one (remote marketplace listing, remote discoverable
            // suggestions, and the app-server installed-marketplace read that
            // fetches when the cache is absent) read this cache live on each request.
            None if seed.as_ref().map_or(plugins.is_empty(), |seed| {
                seed[..] == crate::remote::remote_installed_plugins_seed_entries(&plugins)[..]
            }) =>
            {
                *cache = Some(plugins.into());
                return Some(false);
            }
            _ => {}
        }
        *cache = Some(plugins.into());
        drop(cache);
        self.clear_loaded_plugins_cache();
        Some(true)
    }

    pub fn clear_remote_installed_plugins_cache(&self) -> bool {
        crate::remote::invalidate_remote_installed_plugin_bundle_sync(&self.codex_home);
        let generation = self
            .remote_installed_plugins_cache_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        self.clear_remote_installed_plugins_cache_if_generation(generation, None)
            .unwrap_or(false)
    }

    fn clear_remote_installed_plugins_cache_if_generation(
        &self,
        generation: u64,
        ticket: Option<u64>,
    ) -> Option<bool> {
        let cache = match self.remote_installed_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if self
            .remote_installed_plugins_cache_generation
            .load(Ordering::Acquire)
            != generation
            || ticket.is_some_and(|ticket| {
                ticket
                    < self
                        .remote_installed_plugins_accepted_fetch
                        .load(Ordering::Acquire)
            })
        {
            return None;
        }
        if let Some(ticket) = ticket {
            self.remote_installed_plugins_accepted_fetch
                .store(ticket, Ordering::Release);
        }
        Some(self.clear_remote_installed_plugins_cache_locked(cache))
    }

    fn clear_remote_installed_plugins_cache_locked(
        &self,
        mut cache: std::sync::RwLockWriteGuard<'_, Option<Arc<[RemoteInstalledPlugin]>>>,
    ) -> bool {
        // Dropping an empty observation leaves the effective plugin set unchanged
        // (see write_remote_installed_plugins_cache_if_generation), so it only
        // resets the cache for the next live read. Retiring a startup seed that
        // stood in for the absent cache does change it.
        let seed = self.retire_remote_installed_plugins_seed();
        match cache.take() {
            None if seed.is_none() => return false,
            Some(plugins) if plugins.is_empty() => return false,
            _ => {}
        }
        drop(cache);
        self.clear_loaded_plugins_cache();
        true
    }

    pub fn maybe_start_remote_plugin_caches_refresh(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        self.maybe_start_remote_installed_plugins_cache_refresh_with_notify(
            config,
            auth.clone(),
            RemoteInstalledPluginsCacheRefreshNotify::IfCacheChanged,
            on_effective_plugins_changed,
        );

        self.maybe_start_recommended_plugins_refresh(config, auth);
    }

    fn maybe_start_recommended_plugins_refresh(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
    ) {
        let manager = Arc::clone(self);
        let config = config.clone();
        tokio::spawn(async move {
            manager.recommended_plugins_mode_for_config(&config, auth.as_ref()).await;
        });
    }

    pub fn maybe_start_remote_installed_plugins_cache_refresh_after_mutation(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        let generation = self
            .remote_installed_plugins_cache_generation
            .load(Ordering::Acquire);
        if config.plugins_enabled && self.fence_remote_installed_plugins_fetches(generation) {
            self.schedule_remote_installed_plugins_cache_refresh(
                RemoteInstalledPluginsCacheRefreshRequest {
                    service_config: remote_plugin_service_config(config),
                    auth,
                    generation,
                    notify: RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh,
                    on_effective_plugins_changed,
                },
            );
        }
    }

    fn maybe_start_remote_installed_plugins_cache_refresh_with_notify(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        notify: RemoteInstalledPluginsCacheRefreshNotify,
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        if !config.plugins_enabled {
            return;
        }

        self.schedule_remote_installed_plugins_cache_refresh(
            RemoteInstalledPluginsCacheRefreshRequest {
                service_config: remote_plugin_service_config(config),
                auth,
                generation: self
                    .remote_installed_plugins_cache_generation
                    .load(Ordering::Acquire),
                notify,
                on_effective_plugins_changed,
            },
        );
    }

    pub fn maybe_start_remote_installed_plugin_bundle_sync(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        if !config.plugins_enabled {
            crate::remote::invalidate_remote_installed_plugin_bundle_sync(&self.codex_home);
            return;
        }

        let generation = self.remote_installed_plugins_cache_generation.load(Ordering::Acquire);
        let ticket = self.begin_remote_installed_plugins_fetch();
        let service_config = remote_plugin_service_config(config);
        let on_local_cache_changed = {
            let manager = Arc::clone(self);
            let callback = on_effective_plugins_changed.clone();
            Arc::new(move || {
                // A newly installed bundle need not have a previously cached
                // root to revalidate. Invalidate even without a network result.
                let cache = manager.remote_installed_plugins_cache.write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if manager.remote_installed_plugins_cache_generation.load(Ordering::Acquire)
                    != generation
                {
                    return;
                }
                manager.clear_loaded_plugins_cache();
                drop(cache);
                if let Some(callback) = &callback {
                    callback();
                }
            })
        };
        let on_installed_snapshot = {
            let manager = Arc::clone(self);
            let service_config = service_config.clone();
            let auth = auth.clone();
            Arc::new(move |snapshot: Option<Vec<RemoteInstalledPlugin>>| {
                if let Some(plugins) = snapshot {
                    if let Some(true) = manager.accept_remote_installed_plugins(
                        &service_config, auth.as_ref(), plugins, generation, ticket,
                    ) && let Some(callback) = &on_effective_plugins_changed
                    {
                        callback();
                    }
                } else {
                    // Signed URLs can fail independently of ordinary inventory.
                    // Fetch that representation only on the failure path; a
                    // partial signed response cannot replace accepted state.
                    manager.schedule_remote_installed_plugins_cache_refresh(
                        RemoteInstalledPluginsCacheRefreshRequest {
                            service_config: service_config.clone(),
                            auth: auth.clone(),
                            generation,
                            notify: RemoteInstalledPluginsCacheRefreshNotify::IfCacheChanged,
                            on_effective_plugins_changed: on_effective_plugins_changed.clone(),
                        },
                    );
                }
            })
        };

        crate::remote::maybe_start_remote_installed_plugin_bundle_sync(
            self.codex_home.clone(),
            service_config,
            auth,
            Some(on_local_cache_changed),
            Some(on_installed_snapshot),
        );
    }

    fn accept_remote_installed_plugins(
        &self,
        service_config: &RemotePluginServiceConfig,
        auth: Option<&CodexAuth>,
        plugins: Vec<RemoteInstalledPlugin>,
        generation: u64,
        ticket: u64,
    ) -> Option<bool> {
        let seed = crate::remote::remote_installed_plugins_seed_entries(&plugins);
        let changed = self.write_remote_installed_plugins_cache_if_generation(
            plugins, generation, ticket,
        )?;
        self.persist_remote_installed_plugins_seed(&service_config.chatgpt_base_url, auth, ticket, seed);
        Some(changed)
    }

    fn maybe_start_global_remote_catalog_cache_refresh(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
    ) {
        if !config.plugins_enabled || !config.remote_plugin_enabled {
            return;
        }

        self.schedule_global_remote_catalog_cache_refresh(GlobalRemoteCatalogCacheRefreshRequest {
            service_config: remote_plugin_service_config(config),
            auth,
            generation: self.remote_installed_plugins_cache_generation.load(Ordering::Acquire),
        });
    }

    pub fn maybe_start_plugin_list_background_tasks_for_config(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        scopes: &[PluginMarketplaceScope],
        options: PluginListBackgroundTaskOptions,
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        self.maybe_start_non_curated_plugin_cache_refresh_for_scopes(
            scopes,
            on_effective_plugins_changed.clone(),
        );
        if options.refresh_global_remote_catalog_cache {
            self.maybe_start_global_remote_catalog_cache_refresh(config, auth.clone());
        }
        if config.plugins_enabled && auth.as_ref().is_some_and(CodexAuth::uses_codex_backend) {
            // The compatible complete inventory now comes from bundle
            // reconciliation. Recommendations retain their independent refresh.
            self.maybe_start_recommended_plugins_refresh(config, auth.clone());
        } else {
            self.maybe_start_remote_plugin_caches_refresh(
                config, auth.clone(), on_effective_plugins_changed.clone(),
            );
        }
        self.maybe_start_remote_installed_plugin_bundle_sync(
            config,
            auth,
            on_effective_plugins_changed,
        );
    }

    fn cached_featured_plugin_ids(
        &self,
        cache_key: &FeaturedPluginIdsCacheKey,
    ) -> Option<Vec<String>> {
        {
            let cache = match self.featured_plugin_ids_cache.read() {
                Ok(cache) => cache,
                Err(err) => err.into_inner(),
            };
            let now = Instant::now();
            if let Some(cached) = cache.as_ref()
                && now < cached.expires_at
                && cached.key == *cache_key
            {
                return Some(cached.featured_plugin_ids.clone());
            }
        }

        let mut cache = match self.featured_plugin_ids_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        let now = Instant::now();
        if cache
            .as_ref()
            .is_some_and(|cached| now >= cached.expires_at || cached.key != *cache_key)
        {
            *cache = None;
        }
        None
    }

    fn write_featured_plugin_ids_cache(
        &self,
        cache_key: FeaturedPluginIdsCacheKey,
        featured_plugin_ids: &[String],
        generation: u64,
    ) {
        let mut cache = match self.featured_plugin_ids_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if self.featured_plugin_ids_cache_generation.load(Ordering::Acquire) != generation {
            return;
        }
        *cache = Some(CachedFeaturedPluginIds {
            key: cache_key,
            expires_at: Instant::now() + FEATURED_PLUGIN_IDS_CACHE_TTL,
            featured_plugin_ids: featured_plugin_ids.to_vec(),
        });
    }

    pub async fn featured_plugin_ids_for_config(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) -> Result<Vec<String>, RemotePluginFetchError> {
        if !config.plugins_enabled {
            return Ok(Vec::new());
        }

        let generation = self.featured_plugin_ids_cache_generation.load(Ordering::Acquire);
        let cache_key = featured_plugin_ids_cache_key(config, auth);
        if let Some(featured_plugin_ids) = self.cached_featured_plugin_ids(&cache_key) {
            return Ok(featured_plugin_ids);
        }

        let refresh = {
            let mut refreshes = self.featured_plugin_ids_refreshes.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            refreshes.retain(|_, refresh| refresh.strong_count() != 0);
            let entry = refreshes.entry((cache_key.clone(), generation)).or_default();
            if let Some(refresh) = entry.upgrade() {
                refresh
            } else {
                let refresh = Arc::new(OnceCell::new());
                *entry = Arc::downgrade(&refresh);
                refresh
            }
        };
        let result = refresh.get_or_init(|| async {
            if let Some(ids) = self.cached_featured_plugin_ids(&cache_key) {
                return Ok(ids);
            }
            match crate::remote_legacy::fetch_remote_featured_plugin_ids(
                &remote_plugin_service_config(config),
                auth,
                self.restriction_product,
            ).await {
                Ok(ids) => {
                    self.write_featured_plugin_ids_cache(cache_key, &ids, generation);
                    Ok(ids)
                }
                Err(error) => Err(Arc::new(error)),
            }
        }).await.clone();
        drop(refresh);
        // Share errors only among overlapping callers. A later miss can retry.
        result.map_err(|error| Arc::try_unwrap(error).unwrap_or_else(RemotePluginFetchError::Shared))
    }

    #[instrument(
        level = "trace",
        skip_all,
        fields(
            plugins_enabled = config.plugins_enabled,
            remote_plugin_enabled = config.remote_plugin_enabled
        )
    )]
    pub async fn recommended_plugins_mode_for_config(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) -> RecommendedPluginsMode {
        if !config.plugins_enabled
            || !config.remote_plugin_enabled
            || !auth.is_some_and(CodexAuth::uses_codex_backend)
        {
            return RecommendedPluginsMode::Legacy;
        }

        let generation = self
            .recommended_plugins_cache_generation
            .load(Ordering::Acquire);
        let cache_key = recommended_plugins_cache_key(config, auth, generation);
        if let Some(cached) = self.cached_recommended_plugins_mode(&cache_key) {
            return cached;
        }

        let refresh = {
            let mut refreshes = match self.recommended_plugins_refreshes.write() {
                Ok(refreshes) => refreshes,
                Err(err) => err.into_inner(),
            };
            if let Some(cached) = self.cached_recommended_plugins_mode(&cache_key) {
                return cached;
            }
            refreshes
                .entry(cache_key.clone())
                .or_insert_with(|| Arc::new(OnceCell::new()))
                .clone()
        };

        let mode = refresh
            .get_or_init(|| async {
                match crate::remote::fetch_recommended_plugins(
                    &remote_plugin_service_config(config),
                    auth,
                )
                .await
                {
                    Ok(mode) => {
                        let mut cache = match self.recommended_plugins_cache.write() {
                            Ok(cache) => cache,
                            Err(err) => err.into_inner(),
                        };
                        if self.recommended_plugins_cache_generation.load(Ordering::Acquire)
                            == generation
                        {
                            cache.insert(cache_key.clone(), CachedRecommendations {
                                mode: mode.clone(),
                                retry_after: None,
                            });
                        }
                        mode
                    }
                    Err(err) => {
                        warn!(error = %err, "failed to load recommended plugins");
                        let mut cache = self.recommended_plugins_cache.write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if self.recommended_plugins_cache_generation.load(Ordering::Acquire)
                            == generation
                        {
                            let now = Instant::now();
                            cache.retain(|_, value| value.retry_after.is_none_or(|retry| now < retry));
                            cache.insert(cache_key.clone(), CachedRecommendations {
                                mode: RecommendedPluginsMode::Legacy,
                                retry_after: Some(now + RECOMMENDED_PLUGIN_RETRY_COOLDOWN),
                            });
                        }
                        RecommendedPluginsMode::Legacy
                    }
                }
            })
            .await
            .clone();

        let generation_is_current = self
            .recommended_plugins_cache_generation
            .load(Ordering::Acquire)
            == generation;

        let mut refreshes = match self.recommended_plugins_refreshes.write() {
            Ok(refreshes) => refreshes,
            Err(err) => err.into_inner(),
        };
        if refreshes
            .get(&cache_key)
            .is_some_and(|current| Arc::ptr_eq(current, &refresh))
        {
            refreshes.remove(&cache_key);
        }

        if generation_is_current {
            mode
        } else {
            RecommendedPluginsMode::Legacy
        }
    }

    /// Returns endpoint recommendations eligible for installation in the current client.
    /// `None` selects the legacy discovery workflow.
    #[instrument(level = "trace", skip_all)]
    pub async fn recommended_plugin_candidates_for_config(
        self: &Arc<Self>,
        input: RecommendedPluginCandidatesInput<'_>,
    ) -> Option<Vec<DiscoverableTool>> {
        let RecommendedPluginsMode::Endpoint { plugins } = self
            .recommended_plugins_mode_for_config(input.plugins_config, input.auth)
            .await
        else {
            return None;
        };
        if plugins.is_empty() {
            return Some(Vec::new());
        }
        let Some(installed) = self
            .remote_installed_plugins_for_suggestions(input.plugins_config, input.auth)
            .await
        else {
            // Keep endpoint mode selected. A failed fetch is not an empty
            // inventory and must not switch to legacy discovery.
            return Some(Vec::new());
        };
        Some(Self::recommended_candidates(input, plugins, &installed))
    }

    /// Read advisory recommendations without making model readiness depend on a fetch.
    pub fn cached_recommended_plugin_candidates_for_config(
        self: &Arc<Self>,
        input: RecommendedPluginCandidatesInput<'_>,
    ) -> Option<Vec<DiscoverableTool>> {
        if !input.plugins_config.plugins_enabled
            || !input.plugins_config.remote_plugin_enabled
            || !input.auth.is_some_and(CodexAuth::uses_codex_backend)
        {
            return None;
        }
        let generation = self
            .recommended_plugins_cache_generation
            .load(Ordering::Acquire);
        let key = recommended_plugins_cache_key(input.plugins_config, input.auth, generation);
        let RecommendedPluginsMode::Endpoint { plugins } = self.cached_recommended_plugins_mode(&key)?
        else {
            return None;
        };
        if plugins.is_empty() {
            return Some(Vec::new());
        }
        let generation = self.remote_installed_plugins_cache_generation.load(Ordering::Acquire);
        let Some(installed) = self.remote_installed_plugins_at_observation(Some(generation), None)
        else {
            // These callers are on the turn readiness path. Start or join the
            // owned refresh without waiting and show no unfiltered candidates.
            if let Some(auth) = input.auth
                && auth.get_account_id().is_some_and(|id| !id.is_empty())
            {
                let _ = self.enqueue_missing_remote_installed_plugins(
                    input.plugins_config, auth, generation,
                );
            }
            return Some(Vec::new());
        };
        Some(Self::recommended_candidates(input, plugins, &installed))
    }

    fn recommended_candidates(
        input: RecommendedPluginCandidatesInput<'_>,
        plugins: Vec<crate::remote::RecommendedPlugin>,
        installed: &[RemoteInstalledPlugin],
    ) -> Vec<DiscoverableTool> {
        let installed_plugin_ids = input
            .loaded_plugins
            .plugins()
            .iter()
            .map(|plugin| plugin.config_name.as_str())
            .collect::<HashSet<_>>();
        let installed_remote_plugin_ids = installed
            .iter()
            .filter(|plugin| plugin.marketplace_name == REMOTE_GLOBAL_MARKETPLACE_NAME)
            .map(|plugin| plugin.id.as_str())
            .collect::<HashSet<_>>();
        let disabled_plugin_ids = input
            .disabled_tools
            .iter()
            .filter(|tool| tool.kind == ToolSuggestDiscoverableType::Plugin)
            .map(|tool| tool.id.as_str())
            .collect::<HashSet<_>>();

        let candidates = plugins
            .into_iter()
            .filter(|plugin| {
                !installed_plugin_ids.contains(plugin.config_id.as_str())
                    && !installed_remote_plugin_ids.contains(plugin.remote_plugin_id.as_str())
                    && !disabled_plugin_ids.contains(plugin.config_id.as_str())
            })
            .map(|plugin| {
                DiscoverableTool::from(DiscoverablePluginInfo {
                    id: plugin.config_id,
                    remote_plugin_id: Some(plugin.remote_plugin_id),
                    name: plugin.display_name,
                    description: None,
                    has_skills: false,
                    mcp_server_names: Vec::new(),
                    app_connector_ids: plugin.app_connector_ids,
                })
            })
            .collect();
        filter_request_plugin_install_discoverable_tools_for_client(
            candidates,
            input.app_server_client_name,
        )
    }

    fn cached_recommended_plugins_mode(
        &self,
        cache_key: &RecommendedPluginsCacheKey,
    ) -> Option<RecommendedPluginsMode> {
        let cache = match self.recommended_plugins_cache.read() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        cache.get(cache_key)
            .filter(|entry| entry.retry_after.is_none_or(|retry| Instant::now() < retry))
            .map(|entry| entry.mode.clone())
    }

    pub async fn install_plugin(
        &self,
        config_layer_stack: &ConfigLayerStack,
        request: PluginInstallRequest,
    ) -> Result<PluginInstallOutcome, PluginInstallError> {
        let (resolved, curated_snapshot, marketplace_snapshot) = self
            .resolve_installable_plugin(config_layer_stack, &request)
            .await?;
        let plugin_id = resolved.plugin_id.clone();
        match self.install_resolved_plugin(resolved, curated_snapshot, marketplace_snapshot).await {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                self.track_plugin_install_failed(
                    &plugin_id,
                    plugin_install_error_type(&err),
                    plugin_install_sub_error_type(&err),
                    err.to_string(),
                )
                .await;
                Err(err)
            }
        }
    }

    async fn resolve_installable_plugin(
        &self,
        config_layer_stack: &ConfigLayerStack,
        request: &PluginInstallRequest,
    ) -> Result<(ResolvedMarketplacePlugin, Option<(std::fs::File, String)>, Option<(std::fs::File, String)>), PluginInstallError> {
        let config_layer_stack = config_layer_stack.clone();
        let request = request.clone();
        let codex_home = self.codex_home.clone();
        let restriction_product = self.restriction_product;
        let result = tokio::task::spawn_blocking(move || {
            let curated_root = curated_plugins_repo_path(&codex_home);
            let curated_path = request.marketplace_path.as_path().starts_with(&curated_root)
                || std::fs::canonicalize(request.marketplace_path.as_path()).ok()
                    .zip(std::fs::canonicalize(&curated_root).ok())
                    .is_some_and(|(path, root)| path.starts_with(root));
            let lock_snapshot = || crate::startup_sync::lock_curated_plugins_startup_sync(&codex_home)
                .map_err(|message| MarketplaceError::InvalidMarketplaceFile {
                    path: request.marketplace_path.to_path_buf(), message,
                });
            // Known curated paths are leased before the first read, including
            // activation's temporary missing-root window. Unrelated marketplaces
            // must not wait behind a curated network sync.
            let mut snapshot = if curated_path { Some(lock_snapshot()?) } else { None };
            let mut resolved = find_installable_marketplace_plugin(
                &request.marketplace_path,
                &request.plugin_name,
                restriction_product,
            )?;
            if snapshot.is_none()
                && is_openai_curated_marketplace_name(resolved.plugin_id.marketplace_name())
            {
                snapshot = Some(lock_snapshot()?);
                // A discovery read is not snapshot authority. Select all source
                // and policy facts again under the lease before reading the SHA.
                resolved = find_installable_marketplace_plugin(
                    &request.marketplace_path,
                    &request.plugin_name,
                    restriction_product,
                )?;
            }
            let marketplace_snapshot = if !is_openai_curated_marketplace_name(resolved.plugin_id.marketplace_name()) {
                let marketplace_name = resolved.plugin_id.marketplace_name().to_string();
                let lease = crate::installed_marketplaces::try_lock_marketplace_operation(&codex_home, &marketplace_name)
                    .map_err(|err| MarketplaceError::InvalidMarketplaceFile {
                        path: request.marketplace_path.to_path_buf(),
                        message: format!("marketplace operation is busy or unavailable: {err}"),
                    })?;
                resolved = find_installable_marketplace_plugin(
                    &request.marketplace_path, &request.plugin_name, restriction_product,
                )?;
                if resolved.plugin_id.marketplace_name() != marketplace_name {
                    return Err(MarketplaceError::InvalidMarketplaceFile {
                        path: request.marketplace_path.to_path_buf(),
                        message: "marketplace name changed during install; retry".to_string(),
                    });
                }
                let root = crate::marketplace::marketplace_root_dir(&request.marketplace_path)?;
                let identity = crate::installed_marketplaces::marketplace_source_identity(root.as_path())
                    .map_err(|message| MarketplaceError::InvalidMarketplaceFile {
                        path: request.marketplace_path.to_path_buf(), message,
                    })?;
                Some((lease, identity))
            } else {
                None
            };
            MarketplacePolicy::from_requirements(config_layer_stack.requirements())
                .validate_install(
                    &config_layer_stack,
                    &codex_home,
                    &request.marketplace_path,
                    resolved.plugin_id.marketplace_name(),
                )
                .map_err(|message| MarketplaceError::InvalidMarketplaceFile {
                    path: request.marketplace_path.to_path_buf(),
                    message,
                })?;
            let curated_snapshot = if is_openai_curated_marketplace_name(resolved.plugin_id.marketplace_name()) {
                let version = read_curated_plugins_sha(&codex_home).ok_or_else(|| MarketplaceError::InvalidMarketplaceFile {
                    path: request.marketplace_path.to_path_buf(),
                    message: "local curated marketplace sha is not available".to_string(),
                })?;
                let snapshot = snapshot.ok_or_else(|| MarketplaceError::InvalidMarketplaceFile {
                    path: request.marketplace_path.to_path_buf(),
                    message: "curated marketplace source is not leased".to_string(),
                })?;
                Some((snapshot, curated_plugin_cache_version(&version)))
            } else {
                // Non-curated downloads/copies need no curated snapshot lease.
                drop(snapshot);
                None
            };
            Ok::<_, MarketplaceError>((resolved, curated_snapshot, marketplace_snapshot))
        })
        .await
        .map_err(PluginInstallError::join)?;
        match result {
            Ok(resolved) => Ok(resolved),
            Err(err) => {
                self.track_plugin_install_resolution_failed(&err).await;
                Err(err.into())
            }
        }
    }

    async fn track_plugin_install_resolution_failed(&self, err: &MarketplaceError) {
        let plugin_id = match err {
            MarketplaceError::PluginNotFound {
                plugin_name,
                marketplace_name,
            }
            | MarketplaceError::PluginNotAvailable {
                plugin_name,
                marketplace_name,
            } => PluginId::new(plugin_name.clone(), marketplace_name.clone()).ok(),
            MarketplaceError::Io { .. }
            | MarketplaceError::MarketplaceNotFound { .. }
            | MarketplaceError::InvalidMarketplaceFile { .. }
            | MarketplaceError::PluginsDisabled
            | MarketplaceError::InvalidPlugin(_) => None,
        };
        if let Some(plugin_id) = plugin_id {
            self.track_plugin_install_failed(
                &plugin_id,
                marketplace_error_type(err),
                /*sub_error_type*/ None,
                err.to_string(),
            )
            .await;
        } else {
            tracing::warn!(
                error_type = %marketplace_error_type(err),
                error = %err,
                "plugin install failed while resolving marketplace plugin"
            );
        }
    }

    async fn track_plugin_install_failed(
        &self,
        plugin_id: &PluginId,
        error_type: &'static str,
        sub_error_type: Option<String>,
        error_message: String,
    ) {
        tracing::warn!(
            plugin_id = %plugin_id.as_key(),
            error_type = %error_type,
            sub_error_type = sub_error_type.as_deref(),
            error = %error_message,
            "plugin install failed"
        );
        let analytics_events_client = match self.analytics_events_client.read() {
            Ok(client) => client.clone(),
            Err(err) => err.into_inner().clone(),
        };
        if let Some(analytics_events_client) = analytics_events_client {
            analytics_events_client.track_plugin_install_failed(
                self.telemetry_metadata_for_plugin_id_async(plugin_id).await,
                self.plugin_install_source,
                error_type.to_string(),
            );
        }
    }

    fn enqueue_plugin_lifecycle_telemetry(
        &self,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let (done, next) = tokio::sync::oneshot::channel();
        let previous = self.plugin_telemetry_tail.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(next);
        tokio::spawn(async move {
            // An uninstall following a returned install must not overtake its
            // lifecycle event just because their enrichment takes different time.
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            work.await;
            let _ = done.send(());
        });
    }

    async fn install_resolved_plugin(
        &self,
        resolved: ResolvedMarketplacePlugin,
        curated_snapshot: Option<(std::fs::File, String)>,
        marketplace_snapshot: Option<(std::fs::File, String)>,
    ) -> Result<PluginInstallOutcome, PluginInstallError> {
        let auth_policy = resolved.policy.authentication;
        let store = self.store.clone();
        let codex_home = self.codex_home.clone();
        let manifest_fallback_contents = resolved
            .manifest_fallback
            .contents_if_has_metadata()
            .map(str::to_string);
        // The worker owns staging, config persistence, and commit together so
        // cancelling its caller cannot roll back files while config is written.
        let (result, publication_id) = tokio::task::spawn_blocking(move || -> Result<_, PluginInstallError> {
            let (snapshot, plugin_version) = match curated_snapshot {
                Some((snapshot, version)) => (Some(snapshot), Some(version)),
                None => (None, None),
            };
            let materialized =
                materialize_marketplace_plugin_source(codex_home.as_path(), &resolved.source)
                    .map_err(PluginStoreError::Invalid)?;
            let source_revision = materialized.plugin_source_revision_identity(
                &resolved.source,
                manifest_fallback_contents.as_deref(),
            );
            let source_path = materialized.path;
            let mut pending_install = match (plugin_version, manifest_fallback_contents.as_deref()) {
                (Some(plugin_version), Some(manifest_contents)) => store
                    .begin_install_with_version_and_fallback_manifest(
                        source_path,
                        resolved.plugin_id,
                        plugin_version,
                        manifest_contents,
                    ),
                (Some(plugin_version), None) => store.begin_install_with_version(
                    source_path,
                    resolved.plugin_id,
                    plugin_version,
                ),
                (None, Some(manifest_contents)) => store.begin_install_with_fallback_manifest(
                    source_path,
                    resolved.plugin_id,
                    manifest_contents,
                ),
                (None, None) => store.begin_install(source_path, resolved.plugin_id),
            }?;
            if let Some((_, identity)) = marketplace_snapshot.as_ref() {
                pending_install.bind_marketplace_source(identity)?;
            }
            if let Some(identity) = source_revision.as_deref() {
                pending_install.bind_marketplace_plugin_source_revision(identity)?;
            }
            // begin_install has synchronously copied and bound the source into
            // its owned transaction. Release source leases before config locking.
            drop(snapshot);
            drop(marketplace_snapshot);
            pending_install.prepare_config_enable(codex_home.as_path())?;
            let enabled_restore = set_user_plugin_enabled_blocking_with_restore(
                codex_home.as_path(),
                pending_install.result().plugin_id.as_key(),
                true,
            )
            .map_err(anyhow::Error::from)?;
            // A failed commit rolls the files back, so undo the enable first
            // rather than leave config enabling a plugin that was withdrawn.
            let publication_id = pending_install.publication_id().to_string();
            let result = pending_install.commit_or_restore(|| {
                if let Some(restore) = enabled_restore
                    && let Err(err) =
                        restore_user_plugin_enabled_blocking(codex_home.as_path(), restore)
                {
                    warn!("failed to restore plugin config after failed install commit: {err}");
                }
            })?;
            Ok((result, publication_id))
        })
        .await
        .map_err(PluginInstallError::join)??;

        let analytics_events_client = match self.analytics_events_client.read() {
            Ok(client) => client.clone(),
            Err(err) => err.into_inner().clone(),
        };
        if let Some(analytics_events_client) = analytics_events_client {
            let plugin_id = result.plugin_id.clone();
            let remote_plugin_id = self.cached_remote_plugin_id(&plugin_id);
            let store = self.store.clone();
            self.enqueue_plugin_lifecycle_telemetry(async move {
                let lookup_id = plugin_id.clone();
                let lookup_publication = publication_id.clone();
                let lookup_store = store.clone();
                let (root, local_remote_id) = tokio::task::spawn_blocking(move || {
                    let lease = lookup_store.read_plugin(&lookup_id).ok()
                        .filter(|lease| lease.matches_publication(&lookup_publication));
                    let local_remote_id = lease.as_ref()
                        .and_then(|_| lookup_store.remote_plugin_id(&lookup_id).ok().flatten());
                    (lease.and_then(|lease| lease.root), local_remote_id)
                }).await.unwrap_or_default();

                let mut capability_summary = if let Some(root) = root {
                    plugin_capability_summary_from_root(&plugin_id, &root).await
                } else {
                    None
                };
                // Do not let optional analytics lock out another install or
                // uninstall. Discard enrichment if the source was superseded.
                if capability_summary.is_some() {
                    let lookup_id = plugin_id.clone();
                    let still_current = tokio::task::spawn_blocking(move || {
                        store.read_plugin(&lookup_id).is_ok_and(|lease| lease.matches_publication(&publication_id))
                    }).await.unwrap_or(false);
                    if !still_current {
                        capability_summary = None;
                    }
                }
                analytics_events_client.track_plugin_installed(PluginTelemetryMetadata {
                    plugin_id: Some(plugin_id),
                    remote_plugin_id: remote_plugin_id.or(local_remote_id),
                    capability_summary,
                });
            });
        }

        Ok(PluginInstallOutcome {
            plugin_id: result.plugin_id,
            plugin_version: result.plugin_version,
            installed_path: result.installed_path,
            auth_policy,
        })
    }

    pub async fn uninstall_plugin(&self, plugin_id: String) -> Result<(), PluginUninstallError> {
        let plugin_id = PluginId::parse(&plugin_id)?;
        self.uninstall_plugin_id(plugin_id).await
    }

    async fn uninstall_plugin_id(&self, plugin_id: PluginId) -> Result<(), PluginUninstallError> {
        let analytics_events_client = self
            .analytics_events_client
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let cached_remote_id = analytics_events_client.as_ref()
            .and_then(|_| self.cached_remote_plugin_id(&plugin_id));
        let store = self.store.clone();
        let codex_home = self.codex_home.clone();
        let collect_telemetry = analytics_events_client.is_some();
        let uninstall_id = plugin_id.clone();
        // Keep rollback ownership with the config write even if the request ends.
        let retired = tokio::task::spawn_blocking(move || -> Result<_, PluginUninstallError> {
            let mut pending_uninstall = store.begin_uninstall(&uninstall_id)?;
            pending_uninstall.prepare_config_clear(codex_home.as_path(), &uninstall_id)?;
            let clear_result = apply_user_plugin_config_edits_blocking(
                codex_home.as_path(),
                vec![PluginConfigEdit::Clear {
                    plugin_key: uninstall_id.as_key(),
                }],
            );
            if let Err(err) = clear_result {
                if codex_file_system::atomic_write_error_was_published(&err) {
                    // A late durability error does not undo the config rename.
                    // Finish retiring the cache rather than revive cleared files.
                    pending_uninstall.commit()?;
                }
                return Err(anyhow::Error::from(err).into());
            }
            let retired = pending_uninstall.commit_with_retired_root()?;
            if collect_telemetry {
                Ok(retired)
            } else {
                if let Some(retired) = retired {
                    drop(tokio::task::spawn_blocking(move || drop(retired)));
                }
                Ok(None)
            }
        })
        .await
        .map_err(PluginUninstallError::join)??;

        if let Some(retired) = retired
            && let Some(analytics_events_client) = analytics_events_client
        {
            self.enqueue_plugin_lifecycle_telemetry(async move {
                // Use the transaction's private files, not the mutable live
                // installation. Disposal stays independent of the response.
                let Ok((retired, root, remote_plugin_id)) = tokio::task::spawn_blocking(move || {
                    let root = retired.active_root();
                    let remote_plugin_id = cached_remote_id.or_else(|| {
                        root.as_ref()?;
                        retired.remote_plugin_id().ok().flatten()
                    });
                    (retired, root, remote_plugin_id)
                }).await else { return; };
                if let Some(root) = root {
                    let capability_summary = plugin_capability_summary_from_root(&plugin_id, &root).await;
                    analytics_events_client.track_plugin_uninstalled(PluginTelemetryMetadata {
                        plugin_id: Some(plugin_id),
                        remote_plugin_id,
                        capability_summary,
                    });
                }
                drop(tokio::task::spawn_blocking(move || drop(retired)));
            });
        }

        Ok(())
    }

    /// Blocking catalog listing. Async callers must use the async entry point.
    pub fn list_marketplaces_for_config(
        &self,
        config: &PluginsConfigInput,
        additional_roots: &[AbsolutePathBuf],
        include_openai_curated: bool,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        let catalog = CuratedCatalogListing::acquire(
            self.codex_home.as_path(),
            self.auth_mode(),
            config.plugins_enabled && include_openai_curated,
        );
        let mut outcome = Self::list_marketplaces_with_context(
            &self.store,
            self.codex_home.as_path(),
            self.restriction_product,
            config,
            additional_roots,
            catalog.as_ref(),
            /*source_identities*/ None,
            &mut MarketplaceDiscoveryCache::default(),
        )?;
        outcome.errors.extend(catalog.and_then(CuratedCatalogListing::into_error));
        Ok(outcome)
    }

    /// Preserve request order and first source identity while combining activation
    /// state for the same plugin advertised by more than one repository.
    /// Call on a blocking thread.
    pub fn list_marketplaces_for_scopes(
        &self,
        scopes: &[PluginMarketplaceScope],
        include_openai_curated: bool,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        // One lease for all scopes: otherwise a swap between scopes can merge
        // rows from different curated checkouts into one response.
        let catalog = CuratedCatalogListing::acquire(
            self.codex_home.as_path(),
            self.auth_mode(),
            include_openai_curated && scopes.iter().any(|scope| scope.config.plugins_enabled),
        );
        let mut combined = ConfiguredMarketplaceListOutcome::default();
        let mut discovery_cache = MarketplaceDiscoveryCache::for_scope_count(scopes.len());
        let mut seen = HashMap::<String, (usize, usize)>::new();
        let mut combined_sources = Vec::new();
        for scope in scopes {
            let mut scope_sources = HashMap::new();
            let outcome = Self::list_marketplaces_with_context(
                &self.store,
                self.codex_home.as_path(),
                self.restriction_product,
                &scope.config,
                &scope.roots,
                catalog.as_ref(),
                Some(&mut scope_sources),
                &mut discovery_cache,
            )?;
            combined.errors.extend(outcome.errors);
            for mut marketplace in outcome.marketplaces {
                let marketplace_index = combined.marketplaces.len();
                let source_identity = scope_sources.remove(&marketplace.path);
                let had_plugins = !marketplace.plugins.is_empty();
                let mut plugins = Vec::new();
                for plugin in marketplace.plugins {
                    if let Some(&(marketplace_index, plugin_index)) = seen.get(&plugin.id) {
                        if !source_identity.as_ref().is_some_and(|source| {
                            combined_sources.get(marketplace_index).and_then(Option::as_ref)
                                == Some(source)
                        }) {
                            // Preserve the first declaration without attributing
                            // another source's installation to it.
                            continue;
                        }
                        let previous = &mut combined.marketplaces[marketplace_index].plugins[plugin_index];
                        if !previous.installed && plugin.installed && previous.source.is_install_materialized() {
                            previous.local_version = plugin.local_version.clone();
                        }
                        previous.installed |= plugin.installed;
                        previous.enabled |= plugin.enabled;
                        if previous.installed_version.is_none() {
                            previous.installed_version = plugin.installed_version;
                        }
                    } else {
                        seen.insert(plugin.id.clone(), (marketplace_index, plugins.len()));
                        plugins.push(plugin);
                    }
                }
                marketplace.plugins = plugins;
                if !marketplace.plugins.is_empty()
                    || (!had_plugins && !combined.marketplaces.iter()
                        .any(|previous| previous.path == marketplace.path))
                {
                    combined_sources.push(source_identity);
                    combined.marketplaces.push(marketplace);
                }
            }
        }
        combined.errors.extend(catalog.and_then(CuratedCatalogListing::into_error));
        Ok(combined)
    }

    pub async fn list_marketplaces_for_config_async(
        &self,
        config: &PluginsConfigInput,
        include_openai_curated: bool,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        self.list_marketplaces_async(config, include_openai_curated, /*retain_curated*/ false)
            .await
            .map(|(outcome, _)| outcome)
    }

    pub(crate) async fn list_tool_suggest_marketplaces(
        &self,
        config: &PluginsConfigInput,
        include_openai_curated: bool,
    ) -> Result<
        (ConfiguredMarketplaceListOutcome, Option<Arc<CuratedToolSuggestSnapshot>>),
        MarketplaceError,
    > {
        self.list_marketplaces_async(config, include_openai_curated, /*retain_curated*/ true)
            .await
    }

    async fn list_marketplaces_async(
        &self,
        config: &PluginsConfigInput,
        include_openai_curated: bool,
        retain_curated: bool,
    ) -> Result<
        (ConfiguredMarketplaceListOutcome, Option<Arc<CuratedToolSuggestSnapshot>>),
        MarketplaceError,
    > {
        let store = self.store.clone();
        let codex_home = self.codex_home.clone();
        let auth_mode = self.auth_mode();
        let restriction_product = self.restriction_product;
        let config = config.clone();
        let dispatcher = tracing::dispatcher::get_default(Clone::clone);
        tokio::task::spawn_blocking(move || {
            tracing::dispatcher::with_default(&dispatcher, || {
                let catalog = CuratedCatalogListing::acquire(
                    codex_home.as_path(),
                    auth_mode,
                    config.plugins_enabled && include_openai_curated,
                );
                let mut outcome = Self::list_marketplaces_with_context(
                    &store,
                    codex_home.as_path(),
                    restriction_product,
                    &config,
                    &[],
                    catalog.as_ref(),
                    /*source_identities*/ None,
                    &mut MarketplaceDiscoveryCache::default(),
                )?;
                let snapshot = if retain_curated {
                    catalog.and_then(|catalog| {
                        catalog.into_tool_suggest_snapshot(codex_home.as_path(), &mut outcome)
                    })
                } else {
                    outcome.errors.extend(catalog.and_then(CuratedCatalogListing::into_error));
                    None
                };
                Ok((outcome, snapshot))
            })
        })
        .await
        .map_err(|err| {
            MarketplaceError::InvalidPlugin(format!("failed to list plugin marketplaces: {err}"))
        })?
    }

    fn list_marketplaces_with_context(
        store: &PluginStore,
        codex_home: &Path,
        restriction_product: Option<Product>,
        config: &PluginsConfigInput,
        additional_roots: &[AbsolutePathBuf],
        catalog: Option<&CuratedCatalogListing>,
        mut source_identities: Option<&mut HashMap<AbsolutePathBuf, String>>,
        discovery_cache: &mut MarketplaceDiscoveryCache,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        if !config.plugins_enabled {
            return Ok(ConfiguredMarketplaceListOutcome::default());
        }

        let configured_plugins = configured_plugins_from_stack(&config.config_layer_stack, codex_home);
        let effective_config = config.config_layer_stack.effective_config();
        let mode = MarketplaceListingMode::ProductFiltered(restriction_product);
        let marketplace_outcome = Self::list_marketplaces_with_policy(
            codex_home,
            config,
            additional_roots,
            catalog.and_then(CuratedCatalogListing::available_root),
            /*observations*/ None,
            mode,
            discovery_cache,
        );
        let mut seen_plugin_keys = HashSet::new();
        let marketplaces = marketplace_outcome
            .marketplaces
            .into_iter()
            .filter_map(|marketplace| {
                let marketplace_name = marketplace.name.clone();
                let source_identity = marketplace.source_identity;
                let curated = is_openai_curated_marketplace_name(&marketplace_name);
                let configured_source = effective_config.get("marketplaces")
                    .and_then(|marketplaces| marketplaces.get(&marketplace_name))
                    .filter(|_| !curated)
                    .map(|marketplace| crate::installed_marketplaces::configured_marketplace_source_identity(
                        &marketplace_name, marketplace,
                    ));
                let plugins = marketplace
                    .plugins
                    .into_iter()
                    .filter_map(|plugin| {
                        let plugin_key = format!("{}@{marketplace_name}", plugin.name);
                        // Discovery is first-source-wins, including declarations that
                        // display mode excludes before loading plugin metadata.
                        if !seen_plugin_keys.insert(plugin_key.clone())
                            || !mode.includes_metadata(plugin.policy.products.as_deref())
                        {
                            return None;
                        }
                        let configured = configured_plugins.get(&plugin_key);
                        let installation = configured
                            .and_then(|_| PluginId::new(plugin.name.clone(), marketplace_name.clone()).ok())
                            .and_then(|plugin_id| store.read_plugin(&plugin_id).ok())
                            .filter(|installation| {
                                curated || (installation.matches_marketplace_source(&source_identity)
                                    && configured_source.as_ref().is_none_or(|expected| {
                                        expected.as_ref().is_ok_and(|expected| {
                                            installation.matches_marketplace_source(expected)
                                        })
                                    }))
                            });
                        let installed_root = installation.as_ref()
                            .and_then(|installation| installation.root.as_ref());
                        let installed_version = installed_root
                            .and_then(|root| root.as_path().file_name()?.to_str())
                            .map(str::to_string);
                        let installed = installed_version.is_some();
                        // Enabled is the configured preference; only the
                        // installation and its metadata are source-bound.
                        let enabled = configured.is_some_and(|plugin| plugin.enabled);
                        let mut interface = plugin.interface;
                        let mut local_version = plugin.local_version;
                        let manifest_fallback = plugin.manifest_fallback.clone();
                        if installed
                            && plugin.source.is_install_materialized()
                            && let Some(plugin_root) = installed_root
                            && let Some(manifest) = load_plugin_manifest(plugin_root.as_path())
                        {
                            local_version = manifest.version.clone();
                            let marketplace_category = interface
                                .as_ref()
                                .and_then(|interface| interface.category.clone());
                            interface = plugin_interface_with_marketplace_category(
                                manifest.interface,
                                marketplace_category,
                            );
                        }

                        Some(ConfiguredMarketplacePlugin {
                            id: plugin_key,
                            installed_version,
                            installed,
                            enabled,
                            name: plugin.name,
                            local_version,
                            source: plugin.source,
                            policy: plugin.policy,
                            keywords: plugin.keywords,
                            interface,
                            manifest_fallback,
                        })
                    })
                    .collect::<Vec<_>>();

                if !plugins.is_empty()
                    && let Some(source_identities) = source_identities.as_deref_mut()
                {
                    source_identities.insert(marketplace.path.clone(), source_identity);
                }
                (!plugins.is_empty()).then_some(ConfiguredMarketplace {
                    name: marketplace.name,
                    path: marketplace.path,
                    interface: marketplace.interface,
                    plugins,
                })
            })
            .collect();

        Ok(ConfiguredMarketplaceListOutcome {
            marketplaces,
            errors: marketplace_outcome.errors,
        })
    }

    /// Blocking discovery: call on a blocking thread.
    pub fn discover_marketplaces_for_config(
        &self,
        config: &PluginsConfigInput,
        additional_roots: &[AbsolutePathBuf],
    ) -> Result<MarketplaceListOutcome, MarketplaceError> {
        self.discover_marketplaces_for_config_inner(config, additional_roots, None)
    }

    /// Blocking discovery with the configured-root facts used by the CLI to
    /// render diagnostics and source attribution without reading the roots again.
    pub fn discover_marketplaces_for_config_with_observations(
        &self,
        config: &PluginsConfigInput,
    ) -> Result<
        (
            MarketplaceListOutcome,
            HashMap<AbsolutePathBuf, ConfiguredMarketplaceRootObservation>,
        ),
        MarketplaceError,
    > {
        let mut observations = HashMap::new();
        let outcome =
            self.discover_marketplaces_for_config_inner(config, &[], Some(&mut observations))?;
        Ok((outcome, observations))
    }

    fn discover_marketplaces_for_config_inner(
        &self,
        config: &PluginsConfigInput,
        additional_roots: &[AbsolutePathBuf],
        observations: Option<&mut HashMap<AbsolutePathBuf, ConfiguredMarketplaceRootObservation>>,
    ) -> Result<MarketplaceListOutcome, MarketplaceError> {
        if !config.plugins_enabled && observations.is_none() {
            return Ok(MarketplaceListOutcome::default());
        }

        let catalog = CuratedCatalogListing::acquire(
            self.codex_home.as_path(),
            self.auth_mode(),
            config.plugins_enabled,
        );
        let mut outcome = Self::list_marketplaces_with_policy(
            self.codex_home.as_path(),
            config,
            additional_roots,
            catalog.as_ref().and_then(CuratedCatalogListing::available_root),
            observations,
            MarketplaceListingMode::Full,
            &mut MarketplaceDiscoveryCache::default(),
        );
        outcome.errors.extend(catalog.and_then(CuratedCatalogListing::into_error));
        Ok(outcome)
    }

    pub(crate) async fn tool_suggest_metadata_for_marketplace_plugin(
        &self,
        marketplace_name: &str,
        plugin: &ConfiguredMarketplacePlugin,
        skill_config_rules: &SkillConfigRules,
        curated_snapshot: Option<&Arc<CuratedToolSuggestSnapshot>>,
    ) -> Result<PluginCapabilitySummary, MarketplaceError> {
        let fragment = self
            .tool_suggest_metadata_cache
            .metadata_for_plugin(
                marketplace_name,
                plugin,
                self.restriction_product,
                curated_snapshot,
            )
            .await?;
        Ok(fragment.project(skill_config_rules, self.auth_mode()))
    }

    pub async fn read_plugin_for_config(
        &self,
        config: &PluginsConfigInput,
        request: &PluginReadRequest,
    ) -> Result<PluginReadOutcome, MarketplaceError> {
        if !config.plugins_enabled {
            return Err(MarketplaceError::PluginsDisabled);
        }

        let config_for_read = config.clone();
        let request_for_read = request.clone();
        let store = self.store.clone();
        let codex_home = self.codex_home.clone();
        let restriction_product = self.restriction_product;
        let read = tokio::task::spawn_blocking(move || {
            // Take the short publication lease before even resolving the path:
            // an alias into the checkout can be temporarily unresolvable during
            // a swap. Unrelated markets drop it after the initial source lookup.
            let catalog = lock_curated_plugins_catalog(&codex_home);
            let curated_root = curated_plugins_repo_path(&codex_home);
            let canonical_curated_root = std::fs::canonicalize(&curated_root).ok();
            let is_curated_path = |path: &Path| {
                path.starts_with(&curated_root)
                    || canonical_curated_root.as_ref().is_some_and(|root| {
                        std::fs::canonicalize(path).is_ok_and(|path| path.starts_with(root))
                    })
            };
            let lock_error = |message| MarketplaceError::InvalidMarketplaceFile {
                path: request_for_read.marketplace_path.to_path_buf(),
                message,
            };
            let curated_marketplace = is_curated_path(request_for_read.marketplace_path.as_path());
            if curated_marketplace && let Err(message) = &catalog {
                return Err(lock_error(message.clone()));
            }
            let plugin = find_marketplace_plugin(
                &request_for_read.marketplace_path,
                &request_for_read.plugin_name,
            )?;
            let reads_curated_checkout = curated_marketplace
                || matches!(&plugin.source, MarketplacePluginSource::Local { path }
                    if is_curated_path(path.as_path()));
            let curated_snapshot = if reads_curated_checkout {
                Some(catalog.map_err(lock_error)?)
            } else {
                drop(catalog);
                None
            };
            MarketplacePolicy::from_requirements(config_for_read.config_layer_stack.requirements())
                .validate_install(
                    &config_for_read.config_layer_stack,
                    &codex_home,
                    &request_for_read.marketplace_path,
                    plugin.plugin_id.marketplace_name(),
                )
                .map_err(|message| MarketplaceError::InvalidMarketplaceFile {
                    path: request_for_read.marketplace_path.to_path_buf(),
                    message,
                })?;
            let product_matches = match plugin.policy.products.as_deref() {
                None => true,
                Some([]) => false,
                Some(products) => restriction_product
                    .is_some_and(|product| product.matches_product_restriction(products)),
            };
            if !product_matches {
                return Err(MarketplaceError::PluginNotFound {
                    plugin_name: plugin.plugin_id.plugin_name().to_string(),
                    marketplace_name: plugin.plugin_id.marketplace_name().to_string(),
                });
            }
            let marketplace_name = plugin.plugin_id.marketplace_name().to_string();
            let plugin_key = plugin.plugin_id.as_key();
            let manifest_fallback = plugin
                .manifest_fallback
                .contents_if_has_metadata()
                .map(|_| plugin.manifest_fallback.clone());
            let configured_plugins =
                configured_plugins_from_stack(&config_for_read.config_layer_stack, &codex_home);
            let configured = configured_plugins.get(&plugin_key);
            let source_root = crate::marketplace::marketplace_root_dir(&request_for_read.marketplace_path)?;
            let source_identity = crate::installed_marketplaces::marketplace_source_identity(source_root.as_path())
                .map_err(MarketplaceError::InvalidPlugin)?;
            let installation = store.read_plugin(&plugin.plugin_id).ok().filter(|installation|
                is_openai_curated_marketplace_name(&marketplace_name)
                    || installation.matches_marketplace_source(&source_identity));
            let installed_version = configured.and_then(|_| installation.as_ref()?.root.as_ref()?
                .as_path().file_name()?.to_str().map(str::to_string));
            let installed = installed_version.is_some();
            let enabled = configured.is_some_and(|plugin| plugin.enabled);
            Ok::<_, MarketplaceError>((
                marketplace_name,
                ConfiguredMarketplacePlugin {
                    id: plugin_key,
                    name: plugin.plugin_id.plugin_name().to_string(),
                    local_version: plugin
                        .manifest
                        .as_ref()
                        .and_then(|manifest| manifest.version.clone()),
                    installed_version,
                    source: plugin.source,
                    policy: plugin.policy,
                    interface: plugin.interface,
                    keywords: plugin
                        .manifest
                        .as_ref()
                        .map(|manifest| manifest.keywords.clone())
                        .unwrap_or_default(),
                    manifest_fallback,
                    installed,
                    enabled,
                },
                curated_snapshot,
            ))
        });
        let (marketplace_name, configured_plugin, curated_snapshot) =
            read.await.map_err(|err| {
                MarketplaceError::InvalidPlugin(format!("failed to read plugin source: {err}"))
            })??;
        let plugin = self
            .read_plugin_detail_with_curated_snapshot(
                config,
                &marketplace_name,
                configured_plugin,
                curated_snapshot,
            )
            .await?;

        Ok(PluginReadOutcome {
            marketplace_name,
            marketplace_path: Some(request.marketplace_path.clone()),
            plugin,
        })
    }

    #[instrument(level = "trace", skip_all)]
    pub async fn read_plugin_detail_for_marketplace_plugin(
        &self,
        config: &PluginsConfigInput,
        marketplace_name: &str,
        plugin: ConfiguredMarketplacePlugin,
    ) -> Result<PluginDetail, MarketplaceError> {
        self.read_plugin_detail_with_curated_snapshot(
            config,
            marketplace_name,
            plugin,
            /*curated_snapshot*/ None,
        )
        .await
    }

    async fn read_plugin_detail_with_curated_snapshot(
        &self,
        config: &PluginsConfigInput,
        marketplace_name: &str,
        plugin: ConfiguredMarketplacePlugin,
        curated_snapshot: Option<File>,
    ) -> Result<PluginDetail, MarketplaceError> {
        if !self.restriction_product_matches(plugin.policy.products.as_deref()) {
            return Err(MarketplaceError::PluginNotFound {
                plugin_name: plugin.name,
                marketplace_name: marketplace_name.to_string(),
            });
        }

        let plugin_id =
            PluginId::new(plugin.name.clone(), marketplace_name.to_string()).map_err(|err| {
                match err {
                    PluginIdError::Invalid(message) => MarketplaceError::InvalidPlugin(message),
                }
            })?;
        let plugin_key = plugin_id.as_key();
        if plugin.source.is_install_materialized() && !plugin.installed {
            let description = remote_plugin_install_required_description(&plugin.source);
            return Ok(PluginDetail {
                id: plugin_key,
                name: plugin.name,
                local_version: None,
                description: Some(description),
                source: plugin.source,
                policy: plugin.policy,
                interface: plugin.interface,
                keywords: plugin.keywords,
                installed: plugin.installed,
                enabled: plugin.enabled,
                skills: Vec::new(),
                disabled_skill_paths: HashSet::new(),
                hooks: Vec::new(),
                apps: Vec::new(),
                app_category_by_id: HashMap::new(),
                mcp_server_names: Vec::new(),
                details_unavailable_reason: Some(
                    PluginDetailsUnavailableReason::InstallRequiredForRemoteSource,
                ),
            });
        }

        let store = self.store.clone();
        let codex_home = self.codex_home.clone();
        let source = plugin.source.clone();
        let installed = plugin.installed;
        let plugin_id_for_read = plugin_id.clone();
        let plugin_key_for_read = plugin_key.clone();
        let fallback = plugin.manifest_fallback.clone();
        let effective_config = config.config_layer_stack.effective_config();
        let marketplace_name = marketplace_name.to_string();
        let (source_path, manifest, _installation, _marketplace_lease, curated_snapshot) = tokio::task::spawn_blocking(move || {
            let marketplace_lease = if is_openai_curated_marketplace_name(&marketplace_name) {
                None
            } else {
                Some(crate::installed_marketplaces::lock_marketplace_publication_for_detail(
                    &codex_home, &marketplace_name,
                ).map_err(MarketplaceError::InvalidPlugin)?)
            };
            let expected_source = effective_config.get("marketplaces")
                .and_then(|marketplaces| marketplaces.get(&marketplace_name))
                .filter(|_| !is_openai_curated_marketplace_name(&marketplace_name))
                .map(|marketplace| {
                    crate::installed_marketplaces::resolve_configured_marketplace_root(
                        &marketplace_name, marketplace, &crate::installed_marketplaces::marketplace_install_root(&codex_home),
                    ).ok_or_else(|| MarketplaceError::InvalidPlugin("marketplace source/ref no longer matches configuration".to_string()))?;
                    crate::installed_marketplaces::configured_marketplace_source_identity(
                        &marketplace_name, marketplace,
                    ).map_err(MarketplaceError::InvalidPlugin)
                }).transpose()?;
            let installation = if source.is_install_materialized() && installed {
                let installation = store.read_plugin(&plugin_id_for_read)
                    .map_err(|err| MarketplaceError::InvalidPlugin(err.to_string()))?;
                if expected_source.as_ref().is_some_and(|expected|
                    !installation.matches_marketplace_source(expected))
                {
                    return Err(MarketplaceError::InvalidPlugin("installed plugin marketplace source changed; reload the listing".to_string()));
                }
                Some(installation)
            } else { None };
            let source_path = if let Some(installation) = installation.as_ref() {
                installation.root.clone().ok_or_else(|| MarketplaceError::InvalidPlugin(format!(
                    "installed plugin cache entry is missing for {plugin_key_for_read}"
                )))?
            } else {
                materialize_marketplace_plugin_source(&codex_home, &source)
                    .map_err(MarketplaceError::InvalidPlugin)?
                    .path
            };
            if !source_path.as_path().is_dir() {
                return Err(MarketplaceError::InvalidPlugin(
                    "path does not exist or is not a directory".to_string(),
                ));
            }
            let manifest =
                if let Some(manifest_path) = codex_plugin::find_plugin_manifest_path(source_path.as_path()) {
                    load_plugin_manifest_at_path(source_path.as_path(), &manifest_path)
                } else {
                    fallback
                        .as_ref()
                        .and_then(|fallback| fallback.parse_for_plugin_root(source_path.as_path()))
                }
                .ok_or_else(|| {
                    MarketplaceError::InvalidPlugin("missing or invalid plugin.json".to_string())
                })?;
            Ok::<_, MarketplaceError>((source_path, manifest, installation, marketplace_lease, curated_snapshot))
        })
        .await
        .map_err(|err| {
            MarketplaceError::InvalidPlugin(format!("failed to materialize plugin source: {err}"))
        })??;
        let description = manifest.description.clone();
        let marketplace_category = plugin
            .interface
            .as_ref()
            .and_then(|interface| interface.category.clone());
        let interface = plugin_interface_with_marketplace_category(
            manifest.interface.clone(),
            marketplace_category,
        );
        let plugin_data_root = self.store.plugin_data_root(&plugin_id);
        let restriction_product = self.restriction_product;
        let skill_rules = codex_core_skills::config_rules::skill_config_rules_from_stack(
            &config.config_layer_stack,
        );
        let manifest_paths = manifest.paths.clone();
        // The read task owns the leases, including when the caller is cancelled
        // while its blocking hook read is still running.
        let ((resolved_skills, hook_result, mut app_declarations, mut mcp_servers), manifest) =
            tokio::spawn(async move {
                let source_path_for_hooks = source_path.clone();
                let plugin_id_for_hooks = plugin_id.clone();
                let manifest_paths_for_hooks = manifest_paths.clone();
                let hooks_task = tokio::task::spawn_blocking(move || {
                    load_plugin_hooks(
                        &source_path_for_hooks,
                        &plugin_id_for_hooks,
                        &plugin_data_root,
                        &manifest_paths_for_hooks,
                    )
                });
                let result = tokio::join!(
                    load_plugin_skills(
                        &source_path,
                        &plugin_id,
                        &manifest,
                        restriction_product,
                        &skill_rules,
                        /*plugin_skill_snapshots*/ None,
                    ),
                    hooks_task,
                    load_plugin_apps_from_manifest(source_path.as_path(), &manifest_paths),
                    load_plugin_mcp_servers_from_manifest(
                        source_path.as_path(),
                        &manifest_paths,
                        /*plugin_policy*/ None,
                    ),
                );
                drop((curated_snapshot, _installation, _marketplace_lease));
                (result, manifest)
            })
            .await
            .map_err(|err| MarketplaceError::InvalidPlugin(format!("failed to read plugin detail: {err}")))?;
        let (hook_sources, _hook_load_warnings) = hook_result
            .map_err(|err| MarketplaceError::InvalidPlugin(format!("failed to read plugin hooks: {err}")))?;
        let hooks = plugin_hook_declarations(&hook_sources)
            .into_iter()
            .map(|hook| PluginHookSummary {
                key: hook.key,
                event_name: hook.event_name,
            })
            .collect();
        let auth_mode = self.auth_mode();
        if auth_mode.is_some() {
            apply_app_mcp_routing_policy(
                &mut app_declarations,
                &mut mcp_servers,
                auth_mode,
                /*plugin_active*/ true,
            );
        }
        let apps = app_connector_ids_from_declarations(&app_declarations);
        let mut seen_app_connector_ids = HashSet::new();
        let mut app_category_by_id = HashMap::new();
        for app in &app_declarations {
            if seen_app_connector_ids.insert(app.connector_id.0.as_str())
                && let Some(category) = &app.category
            {
                app_category_by_id.insert(app.connector_id.0.clone(), category.clone());
            }
        }
        let mut mcp_server_names = mcp_servers.into_keys().collect::<Vec<_>>();
        mcp_server_names.sort_unstable();
        mcp_server_names.dedup();

        Ok(PluginDetail {
            id: plugin.id,
            name: plugin.name,
            local_version: manifest.version.clone(),
            description,
            source: plugin.source,
            policy: plugin.policy,
            interface,
            keywords: manifest.keywords,
            installed: plugin.installed,
            enabled: plugin.enabled,
            skills: resolved_skills.skills,
            disabled_skill_paths: resolved_skills.disabled_skill_paths,
            hooks,
            apps,
            app_category_by_id,
            mcp_server_names,
            details_unavailable_reason: None,
        })
    }

    pub fn maybe_start_plugin_startup_tasks_for_config(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth_manager: Arc<AuthManager>,
        reload_config: ConfigLayerReload,
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        if config.plugins_enabled {
            // Before any turn loads plugins and before the startup fetch below.
            self.arm_remote_installed_plugins_seed(config, auth_manager.auth_cached().as_ref());
            let local_cache_refresh_notifier =
                EffectivePluginsChangedNotifier::capture(on_effective_plugins_changed.clone());
            let use_remote_global_catalog =
                config.remote_plugin_enabled && auth_manager.current_auth_uses_codex_backend();
            if !use_remote_global_catalog {
                self.start_curated_repo_sync(
                    config.http_client_factory.clone(),
                    local_cache_refresh_notifier.clone(),
                );
            }
            let should_spawn_marketplace_auto_upgrade = {
                let mut state = match self.configured_marketplace_upgrade_state.write() {
                    Ok(state) => state,
                    Err(err) => err.into_inner(),
                };
                if state.in_flight {
                    false
                } else {
                    state.in_flight = true;
                    true
                }
            };
            if should_spawn_marketplace_auto_upgrade {
                let manager = Arc::clone(self);
                let config = config.clone();
                if let Err(err) = std::thread::Builder::new()
                    .name("plugins-marketplace-auto-upgrade".to_string())
                    .spawn(move || {
                        let outcome = manager.upgrade_configured_marketplaces(
                            &config,
                            /*marketplace_name*/ None,
                            &reload_config,
                            local_cache_refresh_notifier.as_ref(),
                        );
                        match outcome {
                            Ok(outcome) => {
                                for error in outcome.errors {
                                    warn!(
                                        marketplace = error.marketplace_name,
                                        error = %error.message,
                                        "failed to auto-upgrade configured marketplace"
                                    );
                                }
                            }
                            Err(err) => {
                                warn!("failed to auto-upgrade configured marketplaces: {err}");
                            }
                        }

                        let mut state = match manager.configured_marketplace_upgrade_state.write() {
                            Ok(state) => state,
                            Err(err) => err.into_inner(),
                        };
                        state.in_flight = false;
                    })
                {
                    let mut state = match self.configured_marketplace_upgrade_state.write() {
                        Ok(state) => state,
                        Err(err) => err.into_inner(),
                    };
                    state.in_flight = false;
                    warn!("failed to start configured marketplace auto-upgrade task: {err}");
                }
            }
            let config_for_remote_sync = config.clone();
            let manager = Arc::clone(self);
            let auth_manager_for_remote_sync = auth_manager;
            let on_effective_plugins_changed = on_effective_plugins_changed.clone();
            tokio::spawn(async move {
                let auth = auth_manager_for_remote_sync.auth().await;
                if auth.as_ref().is_some_and(CodexAuth::uses_codex_backend) {
                    manager.maybe_start_recommended_plugins_refresh(&config_for_remote_sync, auth.clone());
                } else {
                    manager.maybe_start_remote_plugin_caches_refresh(
                        &config_for_remote_sync,
                        auth.clone(),
                        on_effective_plugins_changed.clone(),
                    );
                }
                let bundle_manager = Arc::clone(&manager);
                let bundle_config = config_for_remote_sync.clone();
                let bundle_auth = auth.clone();
                if let Err(error) = tokio::task::spawn_blocking(move || {
                    bundle_manager.maybe_start_remote_installed_plugin_bundle_sync(
                        &bundle_config,
                        bundle_auth,
                        on_effective_plugins_changed,
                    );
                })
                .await
                {
                    warn!(%error, "remote installed plugin startup worker failed");
                }
                if config_for_remote_sync.remote_plugin_enabled {
                    manager.schedule_global_remote_catalog_cache_refresh(
                        GlobalRemoteCatalogCacheRefreshRequest {
                            service_config: remote_plugin_service_config(&config_for_remote_sync),
                            auth,
                            generation: manager.remote_installed_plugins_cache_generation.load(Ordering::Acquire),
                        },
                    );
                }
            });
        }
    }

    pub fn upgrade_configured_marketplaces_for_config(
        &self,
        config: &PluginsConfigInput,
        marketplace_name: Option<&str>,
        reload_config: &ConfigLayerReload,
    ) -> Result<ConfiguredMarketplaceUpgradeOutcome, String> {
        self.upgrade_configured_marketplaces(
            config,
            marketplace_name,
            reload_config,
            /*on_effective_plugins_changed*/ None,
        )
    }

    fn upgrade_configured_marketplaces(
        &self,
        config: &PluginsConfigInput,
        marketplace_name: Option<&str>,
        reload_config: &ConfigLayerReload,
        on_effective_plugins_changed: Option<&EffectivePluginsChangedNotifier>,
    ) -> Result<ConfiguredMarketplaceUpgradeOutcome, String> {
        let mut outcome = upgrade_configured_git_marketplaces(
            self.codex_home.as_path(),
            &config.config_layer_stack,
            marketplace_name,
            reload_config,
        );
        if let Some(marketplace_name) = marketplace_name
            && outcome.selected_marketplaces.is_empty()
        {
            return Err(format!(
                "marketplace `{marketplace_name}` is not configured as a Git marketplace"
            ));
        }
        if !outcome.upgraded_roots.is_empty() {
            let mut configured_plugin_keys = configured_plugins_from_stack(
                &config.config_layer_stack,
                self.codex_home.as_path(),
            )
            .into_keys()
            .collect::<Vec<_>>();
            configured_plugin_keys.sort_unstable();
            match refresh_non_curated_plugin_cache_if_contents_changed_detailed(
                self.codex_home.as_path(),
                &outcome.upgraded_roots,
                &configured_plugin_keys,
            ) {
                Ok(refresh_outcome) => {
                    self.clear_caches_after_marketplace_source_refresh(
                        refresh_outcome.cache_refreshed,
                        on_effective_plugins_changed,
                    );
                    outcome
                        .errors
                        .extend(refresh_outcome.errors.into_iter().map(|error| {
                            ConfiguredMarketplaceUpgradeError {
                                marketplace_name: error.marketplace_name,
                                message: error.message,
                            }
                        }));
                }
                Err(err) => {
                    self.clear_loaded_plugins_cache();
                    outcome.errors.push(ConfiguredMarketplaceUpgradeError {
                        marketplace_name: marketplace_name
                            .unwrap_or("all configured marketplaces")
                            .to_string(),
                        message: format!(
                            "failed to refresh installed plugin cache after marketplace upgrade: {err}"
                        ),
                    });
                }
            }
        }
        Ok(outcome)
    }

    pub fn maybe_start_non_curated_plugin_cache_refresh(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        roots: &[AbsolutePathBuf],
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        self.schedule_non_curated_plugin_cache_refresh(
            &[PluginMarketplaceScope { config: config.clone(), roots: roots.to_vec() }],
            on_effective_plugins_changed,
        );
    }

    pub fn maybe_start_non_curated_plugin_cache_refresh_for_scopes(
        self: &Arc<Self>,
        scopes: &[PluginMarketplaceScope],
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        self.schedule_non_curated_plugin_cache_refresh(
            scopes, on_effective_plugins_changed,
        );
    }

    fn schedule_remote_installed_plugins_cache_refresh(
        self: &Arc<Self>,
        request: RemoteInstalledPluginsCacheRefreshRequest,
    ) {
        let _ = self.enqueue_remote_installed_plugins_cache_refresh(
            request, /*only_if_missing*/ false,
        );
    }

    fn enqueue_remote_installed_plugins_cache_refresh(
        self: &Arc<Self>,
        mut request: RemoteInstalledPluginsCacheRefreshRequest,
        only_if_missing: bool,
    ) -> Option<watch::Receiver<Option<u64>>> {
        let (should_spawn, receiver) = {
            let mut state = match self.remote_installed_plugins_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            // A delayed old-account callback must not replace the pending refresh
            // for the current account. The publication fence still handles an
            // invalidation racing already-admitted work.
            if request.generation
                != self
                    .remote_installed_plugins_cache_generation
                    .load(Ordering::Acquire)
            {
                return None;
            }
            // Recheck after acquiring the coordinator lock in case a complete
            // observation was published after the caller saw a miss.
            if only_if_missing && self.remote_installed_plugins_cache.read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
            {
                return None;
            }
            let authority = RemoteRefreshAuthority::new(
                &request.service_config, request.auth.as_ref(), request.generation,
            );
            // A post-mutation fence reserves a newer ticket and therefore
            // cannot be satisfied by a GET already in flight.
            if state.requested.is_none()
                && let Some(active) = state.active.as_mut()
                && active.authority == authority
                && active.ticket >= self.remote_installed_plugins_accepted_fetch.load(Ordering::Acquire)
            {
                if request.on_effective_plugins_changed.is_some() {
                    active.callback = request.on_effective_plugins_changed;
                }
                if matches!(request.notify, RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh) {
                    active.notify = request.notify;
                }
                return Some(active.completion.subscribe());
            }
            let completion = if let Some((existing_request, completion)) = state.requested.as_ref()
                && RemoteRefreshAuthority::new(
                    &existing_request.service_config, existing_request.auth.as_ref(), existing_request.generation,
                ) == authority
            {
                if matches!(
                    existing_request.notify,
                    RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh
                ) {
                    request.notify =
                        RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh;
                }
                if request.on_effective_plugins_changed.is_none() {
                    request.on_effective_plugins_changed =
                        existing_request.on_effective_plugins_changed.clone();
                }
                completion.clone()
            } else {
                watch::channel(None).0
            };
            let receiver = completion.subscribe();
            // A different authority replaces the queued request. Dropping its
            // sender wakes the old waiters without granting access to the new one.
            state.requested = Some((request, completion));
            let should_spawn = !state.in_flight;
            state.in_flight = true;
            (should_spawn, receiver)
        };
        if should_spawn {
            let manager = Arc::clone(self);
            tokio::spawn(async move {
                manager.run_remote_installed_plugins_cache_refresh_loop().await;
            });
        }
        Some(receiver)
    }

    fn schedule_global_remote_catalog_cache_refresh(
        self: &Arc<Self>,
        request: GlobalRemoteCatalogCacheRefreshRequest,
    ) {
        let should_spawn = {
            let mut state = match self.global_remote_catalog_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            let authority = RemoteRefreshAuthority::new(
                &request.service_config, request.auth.as_ref(), request.generation,
            );
            if state.requested.is_none() && state.active.as_ref() == Some(&authority) {
                return;
            }
            state.requested = Some(request);
            if state.in_flight {
                false
            } else {
                state.in_flight = true;
                true
            }
        };
        if !should_spawn {
            return;
        }

        let manager = Arc::clone(self);
        tokio::spawn(async move {
            manager.run_global_remote_catalog_cache_refresh_loop().await;
        });
    }

    fn schedule_non_curated_plugin_cache_refresh(
        self: &Arc<Self>,
        scopes: &[PluginMarketplaceScope],
        on_effective_plugins_changed: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) {
        let scopes = scopes.iter().filter(|scope| scope.config.plugins_enabled)
            .map(|scope| {
                let mut roots = scope.roots.clone();
                roots.sort_unstable();
                roots.dedup();
                (ConfigLayerStackIdentity(Arc::clone(&scope.config.config_layer_stack)), roots)
            }).collect::<Vec<_>>();
        if scopes.is_empty() { return; }
        let request = NonCuratedCacheRefreshRequest { scopes };
        let on_effective_plugins_changed =
            EffectivePluginsChangedNotifier::capture(on_effective_plugins_changed);

        let should_spawn = {
            let mut state = match self.non_curated_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            // Coalesce list requests without indefinitely treating a path or
            // floating source ref as unchanged.
            let deduped = state.requested.as_ref() == Some(&request)
                || (!state.in_flight && state.last_refreshed.as_ref().is_some_and(|(last, at)|
                    *last == request && at.elapsed() < NON_CURATED_PLUGIN_REFRESH_INTERVAL));
            // A pending pass reports to the latest host callback. The worker drops it on exit,
            // because the callback may own the thread manager that owns this manager.
            if on_effective_plugins_changed.is_some() && (state.in_flight || !deduped) {
                state.on_effective_plugins_changed = on_effective_plugins_changed;
            }
            if deduped {
                return;
            }
            state.requested = Some(request);
            if state.in_flight {
                false
            } else {
                state.in_flight = true;
                true
            }
        };
        if !should_spawn {
            return;
        }

        let manager = Arc::clone(self);
        if let Err(err) = std::thread::Builder::new()
            .name("plugins-non-curated-cache-refresh".to_string())
            .spawn(move || manager.run_non_curated_plugin_cache_refresh_loop())
        {
            let mut state = match self.non_curated_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            state.in_flight = false;
            state.requested = None;
            state.on_effective_plugins_changed = None;
            warn!("failed to start non-curated plugin cache refresh task: {err}");
        }
    }

    fn start_curated_repo_sync(
        self: &Arc<Self>,
        http_client_factory: HttpClientFactory,
        on_effective_plugins_changed: Option<EffectivePluginsChangedNotifier>,
    ) {
        let manager = Arc::clone(self);
        let codex_home = self.codex_home.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("plugins-curated-repo-sync".to_string())
            .spawn(move || {
                // Claim the actual destination even when callers use aliases or
                // the home does not yet exist. Do this off the startup caller.
                let codex_home = match std::fs::create_dir_all(codex_home.as_path())
                    .and_then(|()| std::fs::canonicalize(codex_home.as_path()))
                {
                    Ok(path) => path,
                    Err(err) => {
                        warn!("failed to resolve curated plugin sync home: {err}");
                        return;
                    }
                };
                let homes = CURATED_REPO_SYNC_HOMES.get_or_init(Mutex::default);
                if !homes.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(codex_home.clone())
                {
                    return;
                }
                let release_failed_sync = || {
                    homes.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&codex_home);
                };
                match sync_openai_plugins_repo(codex_home.as_path(), http_client_factory) {
                    Ok(curated_plugin_version) => {
                        let configured_curated_plugin_ids =
                            configured_curated_plugin_ids_from_codex_home(codex_home.as_path());
                        match refresh_curated_plugin_cache(
                            codex_home.as_path(),
                            &curated_plugin_version,
                            &configured_curated_plugin_ids,
                        ) {
                            Ok(cache_refreshed) => {
                                manager.clear_caches_after_marketplace_source_refresh(
                                    cache_refreshed,
                                    on_effective_plugins_changed.as_ref(),
                                );
                            }
                            Err(err) => {
                                // Earlier plugins in this pass may already have been reinstalled.
                                manager.publish_installed_plugin_cache_refresh(
                                    on_effective_plugins_changed.as_ref(),
                                );
                                release_failed_sync();
                                warn!("failed to refresh curated plugin cache after sync: {err}");
                            }
                        }
                    }
                    Err(err) => {
                        release_failed_sync();
                        warn!("failed to sync curated plugins repo: {err}");
                    }
                }
            })
        {
            warn!("failed to start curated plugins repo sync task: {err}");
        }
    }

    async fn run_remote_installed_plugins_cache_refresh_loop(self: Arc<Self>) {
        loop {
            let (request, ticket) = {
                let mut state = self.remote_installed_plugins_cache_refresh_state.write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some((mut request, completion)) = state.requested.take() else {
                    state.in_flight = false;
                    return;
                };
                let ticket = self.begin_remote_installed_plugins_fetch();
                state.active = Some(ActiveInstalledPluginsRefresh {
                    completion,
                    authority: RemoteRefreshAuthority::new(
                        &request.service_config, request.auth.as_ref(), request.generation,
                    ),
                    ticket,
                    notify: request.notify,
                    callback: request.on_effective_plugins_changed.take(),
                });
                (request, ticket)
            };
            let installed_plugins = crate::remote::fetch_remote_installed_plugins(
                &request.service_config, request.auth.as_ref(),
            ).await;
            // Keep the attempt joinable through publication, but hold no
            // coordinator lock while updating the cache.
            let (changed, accepted_success) = match installed_plugins {
                Ok(plugins) => {
                    let accepted = self.accept_remote_installed_plugins(
                        &request.service_config, request.auth.as_ref(), plugins, request.generation, ticket,
                    );
                    (accepted.unwrap_or(false), accepted.is_some())
                }
                Err(RemotePluginCatalogError::AuthRequired | RemotePluginCatalogError::UnsupportedAuthMode) => {
                    let changed = self.clear_remote_installed_plugins_cache_if_generation(request.generation, Some(ticket))
                        .unwrap_or(false);
                    (changed, false)
                }
                Err(err) => {
                    warn!(error = %err, "failed to refresh remote installed plugins cache");
                    (false, false)
                }
            };
            let active = self.remote_installed_plugins_cache_refresh_state.write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .active.take();
            let Some(active) = active else { continue; };
            // Only publication returns a ticket. Closing without one wakes
            // waiters on failure, invalidation or queued-request replacement.
            if accepted_success {
                active.completion.send_replace(Some(ticket));
            }
            drop(active.completion);
            let should_notify = changed || (accepted_success
                && matches!(active.notify, RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh));
            if should_notify && let Some(callback) = active.callback {
                callback();
            }
        }
    }

    async fn run_global_remote_catalog_cache_refresh_loop(self: Arc<Self>) {
        loop {
            let request = {
                let mut state = match self.global_remote_catalog_cache_refresh_state.write() {
                    Ok(state) => state,
                    Err(err) => err.into_inner(),
                };
                match state.requested.take() {
                    Some(request) => {
                        state.active = Some(RemoteRefreshAuthority::new(
                            &request.service_config, request.auth.as_ref(), request.generation,
                        ));
                        request
                    }
                    None => {
                        state.active = None;
                        state.in_flight = false;
                        return;
                    }
                }
            };

            match crate::remote::fetch_and_cache_global_remote_plugin_catalog(
                self.codex_home.as_path(),
                &request.service_config,
                request.auth.as_ref(),
            )
            .await
            {
                Ok(()) => {}
                Err(
                    RemotePluginCatalogError::AuthRequired
                    | RemotePluginCatalogError::UnsupportedAuthMode,
                ) => {}
                Err(err) => {
                    warn!(
                        error = %err,
                        "failed to refresh cached global remote plugin catalog"
                    );
                }
            }
        }
    }

    fn run_non_curated_plugin_cache_refresh_loop(self: Arc<Self>) {
        loop {
            let request = {
                let state = match self.non_curated_cache_refresh_state.read() {
                    Ok(state) => state,
                    Err(err) => err.into_inner(),
                };
                state.requested.clone()
            };

            let Some(request) = request else {
                let mut state = match self.non_curated_cache_refresh_state.write() {
                    Ok(state) => state,
                    Err(err) => err.into_inner(),
                };
                state.in_flight = false;
                state.on_effective_plugins_changed = None;
                return;
            };

            let refresh_result = (|| {
                let scopes = request.scopes.iter().map(|(stack, roots)| PluginMarketplaceScope {
                    config: PluginsConfigInput::new(Arc::clone(&stack.0), true, false, String::new()),
                    roots: roots.clone(),
                }).collect::<Vec<_>>();
                // Cache refresh trusts already-admitted plugins, unlike catalog
                // display's product filter. Merge raw source declarations in the
                // same scope order without routing through display metadata.
                let mut outcome = MarketplaceListOutcome::default();
                let mut seen = HashSet::new();
                let mut discovery_cache = MarketplaceDiscoveryCache::for_scope_count(scopes.len());
                for scope in &scopes {
                    let discovered = Self::list_marketplaces_with_policy(
                        self.codex_home.as_path(),
                        &scope.config,
                        &scope.roots,
                        /*curated_marketplace_path*/ None,
                        /*observations*/ None,
                        MarketplaceListingMode::Full,
                        &mut discovery_cache,
                    );
                    outcome.errors.extend(discovered.errors);
                    for mut marketplace in discovered.marketplaces {
                        marketplace.plugins.retain(|plugin| seen.insert(
                            format!("{}@{}", plugin.name, marketplace.name),
                        ));
                        outcome.marketplaces.push(marketplace);
                    }
                }
                let mut keys = scopes.iter().flat_map(|scope| configured_plugins_from_stack(
                    &scope.config.config_layer_stack, self.codex_home.as_path(),
                ).into_keys()).collect::<Vec<_>>();
                keys.sort_unstable();
                keys.dedup();
                let refreshed = refresh_non_curated_plugin_cache_from_marketplaces(
                    self.codex_home.as_path(),
                    &keys,
                    outcome,
                )?;
                Ok::<_, String>(refreshed)
            })();
            let refreshed = match refresh_result {
                Ok(refresh_outcome) => {
                    if refresh_outcome.cache_refreshed {
                        // Read the callback now: a request that joined this pass may have
                        // supplied it after the pass started.
                        let on_effective_plugins_changed =
                            match self.non_curated_cache_refresh_state.read() {
                                Ok(state) => state.on_effective_plugins_changed.clone(),
                                Err(err) => err.into_inner().on_effective_plugins_changed.clone(),
                            };
                        self.publish_installed_plugin_cache_refresh(
                            on_effective_plugins_changed.as_ref(),
                        );
                    }
                    for error in &refresh_outcome.errors {
                        warn!(
                            marketplace = error.marketplace_name,
                            error = %error.message,
                            "failed to refresh configured plugin cache"
                        );
                    }
                    refresh_outcome.errors.is_empty()
                }
                Err(err) => {
                    self.clear_loaded_plugins_cache();
                    warn!("failed to refresh non-curated plugin cache: {err}");
                    false
                }
            };

            let mut state = match self.non_curated_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            if refreshed {
                state.last_refreshed = Some((request.clone(), Instant::now()));
            }
            if state.requested.as_ref() == Some(&request) {
                state.requested = None;
                state.in_flight = false;
                state.on_effective_plugins_changed = None;
                return;
            }
        }
    }

    fn list_marketplaces_with_policy(
        codex_home: &Path,
        config: &PluginsConfigInput,
        additional_roots: &[AbsolutePathBuf],
        curated_marketplace_path: Option<PathBuf>,
        observations: Option<&mut HashMap<AbsolutePathBuf, ConfiguredMarketplaceRootObservation>>,
        mode: MarketplaceListingMode,
        discovery_cache: &mut MarketplaceDiscoveryCache,
    ) -> MarketplaceListOutcome {
        // The curated catalog remains an additional root in the same sorted order.
        let roots = additional_roots.iter().cloned().chain(
            curated_marketplace_path.and_then(|path| AbsolutePathBuf::try_from(path).ok()),
        );
        let policy = MarketplacePolicy::from_requirements(config.config_layer_stack.requirements());
        let user_config = config.config_layer_stack.effective_config();
        let discover = config.plugins_enabled || observations.is_none();
        let home = discover.then(home_dir).flatten();
        list_configured_marketplaces_with_home(
            codex_home,
            &config.config_layer_stack,
            roots,
            home.as_deref(),
            |path, name| {
                policy
                    .validate_install_with_user_config(Some(&user_config), codex_home, path, name)
                    .is_ok()
            },
            observations,
            discover,
            mode,
            discovery_cache,
        )
    }
}

// This owns the catalog lease from before discovery's first file probe
// until all marketplace manifests and local bundle metadata have been read.
struct CuratedCatalogListing {
    root: PathBuf,
    api: bool,
    lease: Result<File, String>,
}

impl CuratedCatalogListing {
    fn acquire(codex_home: &Path, auth_mode: Option<AuthMode>, include: bool) -> Option<Self> {
        if !include {
            return None;
        }
        let api = matches!(auth_mode, Some(AuthMode::ApiKey | AuthMode::BedrockApiKey));
        let root = if api {
            curated_plugins_api_marketplace_path(codex_home)
        } else {
            curated_plugins_repo_path(codex_home)
        };
        Some(Self {
            root,
            api,
            lease: lock_curated_plugins_catalog(codex_home),
        })
    }

    fn available_root(&self) -> Option<PathBuf> {
        self.lease.as_ref().ok()?;
        let exists = if self.api {
            self.root.is_file()
        } else {
            self.root.is_dir()
        };
        exists.then(|| self.root.clone())
    }

    fn into_error(self) -> Option<MarketplaceListError> {
        let message = self.lease.err()?;
        // A lock failure affects the curated catalog, not the other marketplaces.
        let path = AbsolutePathBuf::try_from(self.root).ok()?;
        Some(MarketplaceListError { path, message })
    }

    fn into_tool_suggest_snapshot(
        self,
        codex_home: &Path,
        outcome: &mut ConfiguredMarketplaceListOutcome,
    ) -> Option<Arc<CuratedToolSuggestSnapshot>> {
        if self.lease.is_err() {
            outcome.errors.extend(self.into_error());
            return None;
        }
        let lease = self.lease.ok()?;
        let checkout = curated_plugins_repo_path(codex_home);
        let canonical_checkout = std::fs::canonicalize(&checkout).ok();
        let in_checkout = |path: &Path| {
            path.starts_with(&checkout)
                || canonical_checkout.as_ref().is_some_and(|root| {
                    std::fs::canonicalize(path).is_ok_and(|path| path.starts_with(root))
                })
        };
        let mut plugin_ids = HashSet::new();
        for marketplace in &outcome.marketplaces {
            let curated_marketplace = in_checkout(marketplace.path.as_path());
            for plugin in &marketplace.plugins {
                if curated_marketplace
                    || matches!(&plugin.source, MarketplacePluginSource::Local { path }
                        if in_checkout(path.as_path()))
                {
                    plugin_ids.insert(plugin.id.clone());
                }
            }
        }
        if plugin_ids.is_empty() {
            return None;
        }
        // The export bootstrap can record the non-unique "export-backup" label.
        // Only a commit ID can safely identify content across requests.
        let revision = read_curated_plugins_sha(codex_home)
            .filter(|sha| matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(Arc::<str>::from);
        Some(Arc::new(CuratedToolSuggestSnapshot {
            _lease: lease,
            revision,
            plugin_ids,
        }))
    }
}

/// The checkout and its recorded revision were read under the same publication lease.
pub(crate) struct CuratedToolSuggestSnapshot {
    _lease: File,
    pub(crate) revision: Option<Arc<str>>,
    plugin_ids: HashSet<String>,
}

impl CuratedToolSuggestSnapshot {
    pub(crate) fn contains_plugin(&self, plugin_id: &str) -> bool {
        self.plugin_ids.contains(plugin_id)
    }
}

pub(crate) fn remote_plugin_install_required_description(
    source: &MarketplacePluginSource,
) -> String {
    let source_description = match source {
        MarketplacePluginSource::Git {
            url,
            path,
            ref_name,
            sha,
        } => {
            let mut parts = vec![url.clone()];
            if let Some(path) = path {
                parts.push(format!("path `{path}`"));
            }
            if let Some(ref_name) = ref_name {
                parts.push(format!("ref `{ref_name}`"));
            }
            if let Some(sha) = sha {
                parts.push(format!("sha `{sha}`"));
            }
            parts.join(", ")
        }
        MarketplacePluginSource::Local { path } => path.as_path().display().to_string(),
        MarketplacePluginSource::Npm {
            package,
            version,
            registry,
        } => {
            let mut parts = vec![package.clone()];
            if let Some(version) = version {
                parts.push(format!("version `{version}`"));
            }
            if let Some(registry) = registry {
                parts.push(format!("registry `{registry}`"));
            }
            parts.join(", ")
        }
    };

    let source_kind = if matches!(source, MarketplacePluginSource::Npm { .. }) {
        "an npm plugin"
    } else {
        "a cross-repo plugin"
    };
    format!(
        "This is {source_kind}. Install it to view more detailed information. The source of the plugin is {source_description}."
    )
}

#[derive(Debug, thiserror::Error)]
pub enum PluginInstallError {
    #[error("{0}")]
    Marketplace(#[from] MarketplaceError),

    #[error("{0}")]
    Store(#[from] PluginStoreError),

    #[error("{0}")]
    Config(#[from] anyhow::Error),

    #[error("failed to join plugin install task: {0}")]
    Join(#[from] tokio::task::JoinError),
}

impl PluginInstallError {
    fn join(source: tokio::task::JoinError) -> Self {
        Self::Join(source)
    }

    pub fn is_invalid_request(&self) -> bool {
        matches!(
            self,
            Self::Marketplace(
                MarketplaceError::MarketplaceNotFound { .. }
                    | MarketplaceError::InvalidMarketplaceFile { .. }
                    | MarketplaceError::PluginNotFound { .. }
                    | MarketplaceError::PluginNotAvailable { .. }
                    | MarketplaceError::InvalidPlugin(_)
            ) | Self::Store(PluginStoreError::Invalid(_))
        )
    }
}

fn plugin_install_error_type(err: &PluginInstallError) -> &'static str {
    match err {
        PluginInstallError::Marketplace(err) => marketplace_error_type(err),
        PluginInstallError::Store(err) => plugin_store_error_type(err),
        PluginInstallError::Config(_) => "config",
        PluginInstallError::Join(_) => "join",
    }
}

fn plugin_install_sub_error_type(err: &PluginInstallError) -> Option<String> {
    match err {
        PluginInstallError::Store(err) => err.sub_error_type(),
        PluginInstallError::Marketplace(_)
        | PluginInstallError::Config(_)
        | PluginInstallError::Join(_) => None,
    }
}

fn marketplace_error_type(err: &MarketplaceError) -> &'static str {
    match err {
        MarketplaceError::Io { .. } => "marketplace_io",
        MarketplaceError::MarketplaceNotFound { .. } => "marketplace_not_found",
        MarketplaceError::InvalidMarketplaceFile { .. } => "invalid_marketplace_file",
        MarketplaceError::PluginNotFound { .. } => "plugin_not_found",
        MarketplaceError::PluginNotAvailable { .. } => "plugin_not_available",
        MarketplaceError::PluginsDisabled => "plugins_disabled",
        MarketplaceError::InvalidPlugin(_) => "invalid_plugin",
    }
}

fn plugin_store_error_type(err: &PluginStoreError) -> &'static str {
    match err {
        PluginStoreError::Io { .. } => "store_io",
        PluginStoreError::Invalid(_) => "store_invalid",
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PluginUninstallError {
    #[error("{0}")]
    InvalidPluginId(#[from] PluginIdError),

    #[error("{0}")]
    Store(#[from] PluginStoreError),

    #[error("{0}")]
    Config(#[from] anyhow::Error),

    #[error("failed to join plugin uninstall task: {0}")]
    Join(#[from] tokio::task::JoinError),
}

impl PluginUninstallError {
    fn join(source: tokio::task::JoinError) -> Self {
        Self::Join(source)
    }

    pub fn is_invalid_request(&self) -> bool {
        matches!(self, Self::InvalidPluginId(_))
    }
}
