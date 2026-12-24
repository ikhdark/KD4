use super::LoadedPlugin;
use super::PluginLoadOutcome;
use crate::manifest::PluginManifestInterface;
use crate::marketplace::MarketplaceInterface;
use crate::marketplace::MarketplaceListError;
use crate::marketplace::MarketplacePluginAuthPolicy;
use crate::marketplace::MarketplacePluginManifestFallback;
use crate::marketplace::MarketplacePluginPolicy;
use crate::marketplace::MarketplacePluginSource;
use crate::remote::RecommendedPluginsMode;
use crate::remote::RemoteInstalledPlugin;
use crate::remote::RemotePluginServiceConfig;
use crate::store::PluginStore;
use crate::tool_suggest_metadata::ToolSuggestMetadataCache;
use codex_analytics::AnalyticsEventsClient;
use codex_config::ConfigLayerStack;
use codex_config::types::ToolSuggestDisabledTool;
use codex_http_client::HttpClientFactory;
use codex_login::CodexAuth;
use codex_plugin::AppConnectorId;
use codex_plugin::PluginCapabilitySummary;
use codex_plugin::PluginId;
use codex_plugin::prompt_safe_plugin_description;
use codex_protocol::auth::AuthMode;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::Product;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use tokio::sync::OnceCell;
use tokio::sync::Semaphore;

mod catalog;
mod detail;
mod installed_cache;
mod lifecycle;
mod loading;
mod marketplace_refresh;
mod recommendations;
mod remote_refresh;

pub(crate) use catalog::CuratedToolSuggestSnapshot;
pub(crate) use detail::remote_plugin_install_required_description;
use installed_cache::PersistedInstalledSeed;
use installed_cache::RemoteInstalledPluginsSeed;
pub use lifecycle::PluginInstallError;
pub use lifecycle::PluginUninstallError;
use marketplace_refresh::ConfiguredMarketplaceUpgradeState;
use marketplace_refresh::NonCuratedCacheRefreshState;
use recommendations::CachedFeaturedPluginIds;
use recommendations::CachedRecommendations;
use recommendations::FeaturedPluginIdsCacheKey;
use recommendations::FeaturedPluginIdsRefresh;
use recommendations::RecommendedPluginsCacheKey;
use remote_refresh::GlobalRemoteCatalogCacheRefreshState;
use remote_refresh::RemoteInstalledPluginsCacheRefreshNotify;
use remote_refresh::RemoteInstalledPluginsCacheRefreshState;

#[derive(Debug, Clone)]
pub struct PluginsConfigInput {
    pub config_layer_stack: Arc<ConfigLayerStack>,
    pub chatgpt_base_url: String,
    pub http_client_factory: HttpClientFactory,
}

impl PluginsConfigInput {
    pub fn new(
        config_layer_stack: impl Into<Arc<ConfigLayerStack>>,
        chatgpt_base_url: String,
    ) -> Self {
        Self::new_with_http_client_factory(
            config_layer_stack,
            chatgpt_base_url,
            HttpClientFactory::new(),
        )
    }

    pub fn new_with_http_client_factory(
        config_layer_stack: impl Into<Arc<ConfigLayerStack>>,
        chatgpt_base_url: String,
        http_client_factory: HttpClientFactory,
    ) -> Self {
        Self {
            config_layer_stack: config_layer_stack.into(),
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PluginListBackgroundTaskOptions {
    pub refresh_global_remote_catalog_cache: bool,
}

fn remote_plugin_service_config(config: &PluginsConfigInput) -> RemotePluginServiceConfig {
    RemotePluginServiceConfig::new(
        config.chatgpt_base_url.clone(),
        config.http_client_factory.clone(),
    )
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
        Self {
            config_name: value.id,
            display_name: value.name,
            description: prompt_safe_plugin_description(value.description.as_deref()),
            mcp_server_names: value.mcp_server_names,
            app_connector_ids: value.apps,
        }
    }
}

type WorkspacePolicy = Box<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> + Send + Sync>;

pub struct PluginsManager {
    workspace_policy: std::sync::OnceLock<WorkspacePolicy>,
    workspace_access: tokio::sync::watch::Sender<codex_config::types::WorkspacePluginPolicy>,
    workspace_changed: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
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
    plugin_loads_by_key: std::sync::Mutex<Vec<(PluginLoadCacheKey, Weak<tokio::sync::Semaphore>)>>,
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
}

struct LoadedPluginsCacheEntry {
    key: PluginLoadCacheKey,
    plugins: Vec<LoadedPlugin>,
    remote_ids: HashMap<String, String>,
    resolved_auth_mode: Option<AuthMode>,
    resolved_outcome: PluginLoadOutcome,
    retry_after: Option<std::time::Instant>,
}

#[derive(Default)]
struct LoadedPluginsCache {
    generation: u64,
    entries: Vec<LoadedPluginsCacheEntry>,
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
            workspace_policy: std::sync::OnceLock::new(),
            workspace_access: tokio::sync::watch::Sender::new(codex_config::types::WorkspacePluginPolicy {
                enabled: true,
                revision: 0,
            }),
            workspace_changed: std::sync::OnceLock::new(),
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
        }
    }

    /// Bind the host's account-aware settings reader before loading plugins. The host
    /// owns the settings cache and the distinction between denial and a failed read.
    pub fn set_workspace_policy<F, Fut>(&self, policy: F, changed: Arc<dyn Fn() + Send + Sync>)
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = bool> + Send + 'static,
    {
        self.workspace_changed.get_or_init(|| changed);
        self.workspace_policy.get_or_init(|| Box::new(move || Box::pin(policy())));
    }

    pub async fn workspace_plugins_enabled(&self) -> bool {
        let Some(policy) = self.workspace_policy.get() else {
            return true;
        };
        loop {
            use std::sync::atomic::Ordering;
            let generation = self.remote_installed_plugins_cache_generation.load(Ordering::Acquire);
            let revision = self.workspace_access.borrow().revision;
            let allowed = policy().await;
            // Do not publish a late observation over a newer decision. Retry
            // through the host reader, which reacquires the current account.
            let mut stale = false;
            let changed = self.workspace_access.send_if_modified(|state| {
                stale = state.revision != revision
                    || self.remote_installed_plugins_cache_generation.load(Ordering::Acquire) != generation;
                if stale || state.enabled == allowed {
                    return false;
                }
                state.enabled = allowed;
                state.revision = state.revision.wrapping_add(1);
                true
            });
            if stale {
                continue;
            }
            if changed && let Some(changed) = self.workspace_changed.get() {
                // The shared settings cache may observe a change after startup.
                // Reconcile previously published hooks and managers as for a plugin toggle.
                changed();
            }
            return allowed;
        }
    }

    pub fn workspace_access(&self) -> tokio::sync::watch::Receiver<codex_config::types::WorkspacePluginPolicy> {
        self.workspace_access.subscribe()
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

    fn remote_global_catalog_active(&self) -> bool {
        self.auth_mode().is_some()
    }

    pub fn set_analytics_events_client(&self, analytics_events_client: AnalyticsEventsClient) {
        let mut stored_client = match self.analytics_events_client.write() {
            Ok(client_guard) => client_guard,
            Err(err) => err.into_inner(),
        };
        *stored_client = Some(analytics_events_client);
    }

    pub fn clear_cache(&self) {
        self.clear_loaded_plugins_cache();
        self.clear_featured_plugin_ids_cache();
    }

    /// Invalidates remote plugin state derived from the current authenticated account.
    ///
    /// The generation changes prevent requests started for the previous account from publishing
    /// after the caches have been cleared.
    pub fn invalidate_account_scoped_remote_plugin_caches(&self) -> bool {
        self.clear_featured_plugin_ids_cache();
        self.clear_recommended_plugins_cache();
        self.clear_remote_installed_plugins_cache() || self.workspace_policy.get().is_some()
    }

    fn clear_loaded_plugins_cache(&self) {
        self.tool_suggest_metadata_cache.clear();
        let mut cache = match self.loaded_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        cache.generation = cache.generation.wrapping_add(1);
        cache.entries.clear();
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
        if auth.as_ref().is_some() {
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
}
