//! Loading effective configuration for a working directory or thread.

mod load_cache;
mod policy_generation;
mod requirements_sync;
mod runtime_features;

use self::load_cache::ConfigLoadCache;
use codex_app_server_transport::RemoteControlHandle;
use codex_arg0::Arg0DispatchPaths;
use codex_config::CloudConfigBundleLoader;
use codex_config::ConfigLayerStack;
use codex_config::LoaderOverrides;
use codex_config::ThreadConfigLoader;
use codex_config::loader::load_config_layers_state;
use codex_core::config::Config;
use codex_core::config::ConfigBuilder;
use codex_core::config::ConfigOverrides;
use codex_core::config::PermissionProfileSnapshot;
use codex_exec_server::LOCAL_FS;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::AtomicU64;
use tokio::sync::Notify;
use toml::Value as TomlValue;
pub use policy_generation::ConfigGenerationChanged;
use policy_generation::CloudConfigLoader;

const CONFIG_MANAGER_LOG_TARGET: &str = module_path!();

/// Shared app-server entry point for loading effective Codex configuration.
#[derive(Clone)]
pub struct ConfigManager {
    codex_home: PathBuf,
    // CLI overrides are immutable after construction.
    cli_overrides: Arc<Vec<(String, TomlValue)>>,
    // Recoverable locks contain only complete published values. Writers stage
    // updates first and move previous loader destructors outside the lock.
    runtime_feature_enablement: Arc<RwLock<BTreeMap<String, bool>>>,
    loader_overrides: LoaderOverrides,
    pub(crate) strict_config: bool,
    cloud_config_bundle: Arc<RwLock<CloudConfigLoader>>,
    arg0_paths: Arg0DispatchPaths,
    thread_config_loader: Arc<RwLock<Arc<dyn ThreadConfigLoader>>>,
    load_cache: Arc<RwLock<ConfigLoadCache>>,
    load_generation: Arc<AtomicU64>,
    // One publication owner across plugin/account/MCP and explicit user-layer
    // refreshes. Acquire before capturing any per-thread configuration.
    runtime_refresh_lock: Arc<tokio::sync::Mutex<()>>,
    remote_control_handle: Arc<RwLock<Option<RemoteControlHandle>>>,
    requirements_sync_retry: Arc<Notify>,
}

impl ConfigManager {
    pub fn new(
        codex_home: PathBuf,
        cli_overrides: Vec<(String, TomlValue)>,
        loader_overrides: LoaderOverrides,
        strict_config: bool,
        cloud_config_bundle: CloudConfigBundleLoader,
        arg0_paths: Arg0DispatchPaths,
        thread_config_loader: Arc<dyn ThreadConfigLoader>,
    ) -> Self {
        Self {
            codex_home,
            cli_overrides: Arc::new(cli_overrides),
            runtime_feature_enablement: Arc::new(RwLock::new(BTreeMap::new())),
            loader_overrides,
            strict_config,
            cloud_config_bundle: Arc::new(RwLock::new(CloudConfigLoader {
                bundle: cloud_config_bundle,
                supplied_at_startup: true,
            })),
            arg0_paths,
            thread_config_loader: Arc::new(RwLock::new(thread_config_loader)),
            load_cache: Arc::new(RwLock::new(ConfigLoadCache::default())),
            load_generation: Arc::new(AtomicU64::new(0)),
            runtime_refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            remote_control_handle: Arc::new(RwLock::new(None)),
            requirements_sync_retry: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn codex_home(&self) -> &Path {
        self.codex_home.as_path()
    }

    pub async fn lock_runtime_refresh(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.runtime_refresh_lock.lock().await
    }

    pub(crate) fn user_config_path(&self) -> std::io::Result<AbsolutePathBuf> {
        self.loader_overrides.user_config_path(self.codex_home())
    }

    pub fn current_cli_overrides(&self) -> Vec<(String, TomlValue)> {
        self.cli_overrides.as_ref().clone()
    }

    pub fn replace_thread_config_loader(
        &self,
        thread_config_loader: Arc<dyn ThreadConfigLoader>,
    ) {
        let policy = self.cloud_config_bundle.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut guard = self
            .thread_config_loader
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = std::mem::replace(&mut *guard, thread_config_loader);
        self.invalidate_load_cache_locked("thread_config_loader");
        drop(guard);
        drop(policy);
        drop(previous);
    }

    fn current_thread_config_loader(&self) -> Arc<dyn ThreadConfigLoader> {
        Arc::clone(
            &*self
                .thread_config_loader
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Loads the latest config for `fallback_cwd`. Without a cwd the request is
    /// threadless/global, so project layers are not discovered from the
    /// server process's launch directory.
    pub async fn load_latest_config(
        &self,
        fallback_cwd: Option<PathBuf>,
    ) -> std::io::Result<Config> {
        let ignore_project_config = fallback_cwd.is_none();
        self.load_with_cli_overrides_inner(
            &self.current_cli_overrides(),
            /*request_overrides*/ None,
            ConfigOverrides::default(),
            fallback_cwd,
            ignore_project_config,
            /*persisted_permission_profile*/ None,
        )
        .await
    }

    /// Catalog-wide settings must not inherit the server process's repository.
    pub async fn load_non_project_config(&self) -> std::io::Result<Config> {
        self.load_uncached_config(None).await
    }

    fn config_builder(
        &self,
        cli_overrides: Vec<(String, TomlValue)>,
        fallback_cwd: Option<PathBuf>,
        ignore_project_config: bool,
    ) -> ConfigBuilder {
        ConfigBuilder::default()
            .codex_home(self.codex_home.clone())
            .cli_overrides(cli_overrides)
            .loader_overrides(self.loader_overrides.clone())
            .strict_config(self.strict_config)
            .cloud_config_bundle(self.current_cloud_config_bundle())
            .thread_config_loader(self.current_thread_config_loader())
            .fallback_cwd(fallback_cwd)
            .ignore_project_config(ignore_project_config)
    }

    async fn load_uncached_config(&self, cwd: Option<PathBuf>) -> std::io::Result<Config> {
        let generation = self.policy_generation();
        self.validate_policy_generation(generation)?;
        let ignore_project_config = cwd.is_none();
        let mut config = self
            .config_builder(self.current_cli_overrides(), cwd, ignore_project_config)
            .build()
            .await?;
        self.apply_runtime_overrides(&mut config);
        self.with_current_policy(generation, || config)
    }

    pub async fn load_latest_config_for_thread(
        &self,
        thread_config: &Config,
    ) -> std::io::Result<Config> {
        let generation = self.policy_generation();
        let refreshed_config = self
            .load_latest_config(Some(thread_config.cwd.to_path_buf()))
            .await?;
        let mut config = thread_config
            .rebuild_preserving_session_layers(&refreshed_config)
            .await?;
        self.apply_runtime_overrides(&mut config);
        self.with_current_policy(generation, || config)
    }

    pub async fn load_default_config(&self) -> std::io::Result<Config> {
        let mut config = Config::load_default_with_cli_overrides_for_codex_home(
            self.codex_home.clone(),
            self.current_cli_overrides(),
        )
        .await?;
        if self.loader_overrides.user_config_path.is_some()
            || self.loader_overrides.user_config_profile.is_some()
        {
            let user_config_path = self.loader_overrides.user_config_path(self.codex_home())?;
            config.config_layer_stack = config
                .config_layer_stack
                .with_user_config_profile(
                    &user_config_path,
                    self.loader_overrides.user_config_profile.as_ref(),
                    TomlValue::Table(toml::map::Map::new()),
                )
                .into();
        }
        self.apply_runtime_overrides(&mut config);
        Ok(config)
    }

    pub async fn load_with_overrides(
        &self,
        request_overrides: Option<HashMap<String, serde_json::Value>>,
        typesafe_overrides: ConfigOverrides,
    ) -> std::io::Result<Config> {
        self.load_for_cwd(request_overrides, typesafe_overrides, /*cwd*/ None)
            .await
    }

    pub async fn load_for_cwd(
        &self,
        request_overrides: Option<HashMap<String, serde_json::Value>>,
        typesafe_overrides: ConfigOverrides,
        cwd: Option<PathBuf>,
    ) -> std::io::Result<Config> {
        self.load_with_cli_overrides(
            &self.current_cli_overrides(),
            request_overrides,
            typesafe_overrides,
            cwd,
        )
        .await
    }

    /// Load for cold thread reconstruction using a trusted persisted policy.
    /// The complete snapshot participates in single-flight and cache identity.
    pub async fn load_for_cwd_with_persisted_permissions(
        &self,
        request_overrides: Option<HashMap<String, serde_json::Value>>,
        typesafe_overrides: ConfigOverrides,
        cwd: Option<PathBuf>,
        persisted_permission_profile: Option<PermissionProfileSnapshot>,
    ) -> std::io::Result<Config> {
        self.load_with_cli_overrides_inner(
            &self.current_cli_overrides(),
            request_overrides,
            typesafe_overrides,
            cwd,
            /*ignore_project_config*/ false,
            persisted_permission_profile,
        )
        .await
    }

    pub async fn load_with_cli_overrides(
        &self,
        cli_overrides: &[(String, TomlValue)],
        request_overrides: Option<HashMap<String, serde_json::Value>>,
        typesafe_overrides: ConfigOverrides,
        fallback_cwd: Option<PathBuf>,
    ) -> std::io::Result<Config> {
        self.load_with_cli_overrides_inner(
            cli_overrides,
            request_overrides,
            typesafe_overrides,
            fallback_cwd,
            /*ignore_project_config*/ false,
            /*persisted_permission_profile*/ None,
        )
        .await
    }

    pub async fn load_config_layers_for_cwd(
        &self,
        cwd: AbsolutePathBuf,
    ) -> std::io::Result<ConfigLayerStack> {
        self.load_config_layers(Some(cwd)).await
    }

    pub fn plugin_config_reload_for_cwd(
        &self,
        cwd: AbsolutePathBuf,
    ) -> codex_core_plugins::marketplace_upgrade::ConfigLayerReload {
        self.plugin_config_reload(Some(cwd.to_path_buf()))
    }

    /// Reloads config layers without deriving project context from the server
    /// process's working directory, for threadless/global plugin operations.
    pub fn plugin_config_reload_global(
        &self,
    ) -> codex_core_plugins::marketplace_upgrade::ConfigLayerReload {
        self.plugin_config_reload(None)
    }

    fn plugin_config_reload(
        &self,
        cwd: Option<PathBuf>,
    ) -> codex_core_plugins::marketplace_upgrade::ConfigLayerReload {
        let manager = self.clone();
        let runtime = tokio::runtime::Handle::current();
        Arc::new(move || {
            runtime
                .block_on(manager.load_uncached_config(cwd.clone()))
                .map(|config| config.config_layer_stack.as_ref().clone())
        })
    }

    pub async fn load_config_layers(
        &self,
        cwd: Option<AbsolutePathBuf>,
    ) -> std::io::Result<ConfigLayerStack> {
        self.load_config_layers_with_candidate(cwd)
            .await
            .map(|(layers, _candidate)| layers)
    }

    // A consumer that validates the effective config can reject the exact
    // candidate it used, without clearing a concurrently loaded replacement.
    pub(crate) async fn load_config_layers_with_candidate(
        &self,
        cwd: Option<AbsolutePathBuf>,
    ) -> std::io::Result<(ConfigLayerStack, CloudConfigBundleLoader)> {
        let generation = self.policy_generation();
        self.validate_policy_generation(generation)?;
        let thread_config_loader = self.current_thread_config_loader();
        let loader = self.current_cloud_config_bundle().for_load();
        let layers = load_config_layers_state(
            LOCAL_FS.as_ref(),
            &self.codex_home,
            cwd,
            &self.current_cli_overrides(),
            codex_config::ConfigLoadOptions {
                loader_overrides: self.loader_overrides.clone(),
                strict_config: self.strict_config,
                cloud_config_bundle: loader.clone(),
            },
            thread_config_loader.as_ref(),
        )
        .await;
        match layers {
            Ok(layers) => self.with_current_policy(generation, || (layers, loader)),
            Err(err) => {
                loader.reject_loaded_candidate();
                Err(err)
            }
        }
    }

    fn apply_runtime_overrides(&self, config: &mut Config) {
        self.apply_runtime_feature_enablement(config);
        config.codex_self_exe = self.arg0_paths.codex_self_exe.clone();
    }
}
