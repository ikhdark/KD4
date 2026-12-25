//! The PluginsManager handle: its fields, construction, account state, and starting its background work.

use crate::remote::RecommendedPluginsMode;
use crate::remote::RemoteInstalledPlugin;
use crate::remote::RemotePluginServiceConfig;
use crate::store::PluginStore;
use crate::tool_suggest_metadata::ToolSuggestMetadataCache;
use codex_analytics::AnalyticsEventsClient;
use codex_config::ConfigLayerStack;
use codex_http_client::HttpClientFactory;
use codex_login::CodexAuth;
use codex_protocol::auth::AuthMode;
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
mod featured;
mod global_catalog_refresh;
mod installed_cache;
mod lifecycle;
mod lifecycle_telemetry;
mod loading;
mod marketplace_refresh;
mod non_curated_refresh;
mod recommendations;
mod remote_refresh;
mod workspace_access;

pub(crate) use catalog::CuratedToolSuggestSnapshot;
pub(crate) use detail::remote_plugin_install_required_description;
use installed_cache::PersistedInstalledSeed;
use installed_cache::RemoteInstalledPluginsSeed;
pub use lifecycle::PluginInstallError;
pub use lifecycle::PluginUninstallError;
use marketplace_refresh::ConfiguredMarketplaceUpgradeState;
use crate::manager::non_curated_refresh::NonCuratedCacheRefreshState;
use crate::manager::featured::CachedFeaturedPluginIds;
use recommendations::CachedRecommendations;
use crate::manager::featured::FeaturedPluginIdsCacheKey;
use crate::manager::featured::FeaturedPluginIdsRefresh;
use recommendations::RecommendedPluginsCacheKey;
use crate::manager::global_catalog_refresh::GlobalRemoteCatalogCacheRefreshState;
use remote_refresh::RemoteInstalledPluginsCacheRefreshNotify;
use remote_refresh::RemoteInstalledPluginsCacheRefreshState;
pub use catalog::ConfiguredMarketplace;
pub use catalog::ConfiguredMarketplaceListOutcome;
pub use catalog::ConfiguredMarketplacePlugin;
pub use detail::PluginDetail;
pub use detail::PluginDetailsUnavailableReason;
pub use detail::PluginReadOutcome;
pub use detail::PluginReadRequest;
pub use lifecycle::PluginInstallOutcome;
pub use lifecycle::PluginInstallRequest;
pub use recommendations::RecommendedPluginCandidatesInput;
use loading::ConfigLayerStackIdentity;
use loading::LoadedPluginsCache;
use loading::PluginLoadCacheKey;
use workspace_access::WorkspacePolicy;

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

#[derive(Debug, Clone)]
pub struct PluginMarketplaceScope {
    pub config: PluginsConfigInput,
    pub roots: Vec<AbsolutePathBuf>,
}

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
