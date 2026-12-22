use codex_config::CloudConfigBundleLoader;
use codex_config::ConfigLayerEntry;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::ConfigLayerStackOrdering;
use codex_config::ThreadConfigLoader;
use codex_config::config_toml::ConfigToml;
use codex_config::loader::load_config_layers_state;
use codex_exec_server::LOCAL_FS;
use codex_protocol::config_types::Personality;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use toml::Value as TomlValue;

use super::Config;
use super::ConfigLoadOptions;
use super::LoaderOverrides;
use super::PermissionProfileSnapshot;
use super::find_codex_home_async;
use crate::config_lock::config_without_lock_controls;
use crate::config_lock::lock_layer_from_config;
use crate::config_lock::read_config_lock_from_path;

/// Optional overrides for user configuration (e.g., from CLI flags).
#[derive(Default, Debug, Clone, PartialEq)]
pub struct ConfigOverrides {
    pub model: Option<String>,
    pub cwd: Option<PathBuf>,
    pub approval_policy: Option<AskForApproval>,
    /// Default approval policy for headless clients when no explicit override is set.
    pub headless_approval_policy: Option<AskForApproval>,
    pub default_permissions: Option<String>,
    pub service_tier: Option<Option<String>>,
    pub codex_self_exe: Option<PathBuf>,
    pub base_instructions: Option<String>,
    pub developer_instructions: Option<String>,
    pub personality: Option<Personality>,
    pub show_raw_agent_reasoning: Option<bool>,
    pub bypass_hook_trust: Option<bool>,
    /// Additional directories that should be treated as writable roots for this session.
    pub additional_writable_roots: Vec<PathBuf>,
    /// Explicit absolute runtime workspace roots for this session. When set,
    /// this is the full runtime root list rather than an additive override.
    pub workspace_roots: Option<Vec<AbsolutePathBuf>>,
}

#[derive(Clone, Default)]
pub struct ConfigBuilder {
    codex_home: Option<PathBuf>,
    cli_overrides: Option<Vec<(String, TomlValue)>>,
    harness_overrides: Option<ConfigOverrides>,
    persisted_permission_profile: Option<PermissionProfileSnapshot>,
    loader_overrides: Option<LoaderOverrides>,
    strict_config: bool,
    cloud_config_bundle: CloudConfigBundleLoader,
    thread_config_loader: Option<Arc<dyn ThreadConfigLoader>>,
    fallback_cwd: Option<PathBuf>,
    ignore_project_config: bool,
}

impl ConfigBuilder {
    pub fn codex_home(mut self, codex_home: PathBuf) -> Self {
        self.codex_home = Some(codex_home);
        self
    }

    pub fn cli_overrides(mut self, cli_overrides: Vec<(String, TomlValue)>) -> Self {
        self.cli_overrides = Some(cli_overrides);
        self
    }

    pub fn harness_overrides(mut self, harness_overrides: ConfigOverrides) -> Self {
        self.harness_overrides = Some(harness_overrides);
        self
    }

    /// Keep the already-resolved policy of a resumed/forked session when the
    /// caller has established that the request did not replace its permissions.
    /// This does not resolve a name from disk or bypass current requirements.
    pub fn persisted_permission_profile(mut self, snapshot: PermissionProfileSnapshot) -> Self {
        self.persisted_permission_profile = Some(snapshot);
        self
    }

    pub fn loader_overrides(mut self, loader_overrides: LoaderOverrides) -> Self {
        self.loader_overrides = Some(loader_overrides);
        self
    }

    pub fn strict_config(mut self, strict_config: bool) -> Self {
        self.strict_config = strict_config;
        self
    }

    pub fn cloud_config_bundle(mut self, cloud_config_bundle: CloudConfigBundleLoader) -> Self {
        self.cloud_config_bundle = cloud_config_bundle;
        self
    }

    pub fn thread_config_loader(
        mut self,
        thread_config_loader: Arc<dyn ThreadConfigLoader>,
    ) -> Self {
        self.thread_config_loader = Some(thread_config_loader);
        self
    }

    pub fn fallback_cwd(mut self, fallback_cwd: Option<PathBuf>) -> Self {
        self.fallback_cwd = fallback_cwd;
        self
    }

    /// Load home/system/session configuration without discovering a project.
    pub fn ignore_project_config(mut self, ignore_project_config: bool) -> Self {
        self.ignore_project_config = ignore_project_config;
        self
    }

    pub async fn build(mut self) -> std::io::Result<Config> {
        let loader = self.cloud_config_bundle.for_load();
        self.cloud_config_bundle = loader.clone();
        // Keep the large config-loading future off small runtime thread stacks.
        let result = Box::pin(self.build_inner()).await;
        if result.is_err() {
            loader.reject_loaded_candidate();
        }
        loader
            .publish_if_current(|| result)
            .map_err(std::io::Error::other)?
    }

    async fn build_inner(self) -> std::io::Result<Config> {
        let Self {
            codex_home,
            cli_overrides,
            harness_overrides,
            persisted_permission_profile,
            loader_overrides,
            strict_config,
            cloud_config_bundle,
            thread_config_loader,
            fallback_cwd,
            ignore_project_config,
        } = self;
        let codex_home = match codex_home {
            Some(codex_home) => AbsolutePathBuf::from_absolute_path(codex_home)?,
            None => find_codex_home_async().await?,
        };
        let cli_overrides = cli_overrides.unwrap_or_default();
        let mut harness_overrides = harness_overrides.unwrap_or_default();
        let loader_overrides = loader_overrides.unwrap_or_default();
        let cwd_override = harness_overrides.cwd.as_deref().or(fallback_cwd.as_deref());
        let cwd = match cwd_override {
            Some(path) => AbsolutePathBuf::relative_to_current_dir(path)?,
            None => AbsolutePathBuf::current_dir()?,
        };
        harness_overrides.cwd = Some(cwd.to_path_buf());
        let config_layer_stack = load_config_layers_state(
            LOCAL_FS.as_ref(),
            &codex_home,
            (!ignore_project_config).then_some(cwd),
            &cli_overrides,
            ConfigLoadOptions {
                loader_overrides,
                strict_config,
                cloud_config_bundle,
            },
            thread_config_loader
                .as_deref()
                .unwrap_or(&codex_config::NoopThreadConfigLoader),
        )
        .await?;
        // Each layer has resolved paths relative to its own configuration source.
        let config_toml: ConfigToml = config_layer_stack.deserialize_effective_config()?;
        let config_lock_settings = config_toml
            .debug
            .as_ref()
            .and_then(|debug| debug.config_lockfile.as_ref());
        if let Some(config_lock_load_path) =
            config_lock_settings.and_then(|config_lock| config_lock.load_path.as_ref())
        {
            let allow_codex_version_mismatch = config_lock_settings
                .and_then(|config_lock| config_lock.allow_codex_version_mismatch)
                .unwrap_or(false);
            let save_fields_resolved_from_model_catalog = config_lock_settings
                .and_then(|config_lock| config_lock.save_fields_resolved_from_model_catalog)
                .unwrap_or(true);
            let lockfile_toml = read_config_lock_from_path(config_lock_load_path).await?;
            let expected_lock_config = lockfile_toml.clone();
            let lock_layer = lock_layer_from_config(config_lock_load_path, &lockfile_toml)?;
            let lock_config_toml = config_without_lock_controls(&lockfile_toml.config);
            let lock_config_layer_stack = ConfigLayerStack::new(
                vec![lock_layer],
                config_layer_stack.requirements().clone(),
                config_layer_stack.requirements_toml().clone(),
            )?
            .with_project_discovery_from(&config_layer_stack);
            let mut config = Config::load_config_with_layer_stack(
                LOCAL_FS.as_ref(),
                lock_config_toml,
                harness_overrides,
                persisted_permission_profile,
                codex_home,
                lock_config_layer_stack,
                ignore_project_config,
            )
            .await?;
            config.config_lock_user_config_file = config_layer_stack.get_user_config_file().cloned();
            config.config_lock_toml = Some(Arc::new(expected_lock_config));
            config.config_lock_allow_codex_version_mismatch = allow_codex_version_mismatch;
            config.config_lock_save_fields_resolved_from_model_catalog =
                save_fields_resolved_from_model_catalog;
            return Ok(config);
        }
        Config::load_config_with_layer_stack(
            LOCAL_FS.as_ref(),
            config_toml,
            harness_overrides,
            persisted_permission_profile,
            codex_home,
            config_layer_stack,
            ignore_project_config,
        )
        .await
    }

}

impl Config {
    pub fn has_inherited_reasoning_effort(&self) -> bool {
        self.config_layer_stack.layers_high_to_low().iter()
            .find(|layer| layer.config.get("model_reasoning_effort").is_some())
            .is_some_and(|layer| layer.name.precedence() < ConfigLayerSource::SessionFlags.precedence())
    }

    /// Typed model selections replace the merged model; RPC config and CLI
    /// overrides share the session layer. Only lower-priority defaults may
    /// be reconsidered when the selected model differs from the saved one.
    pub fn inherits_reasoning_effort_for_model(&self, model: &str) -> bool {
        if !self.has_inherited_reasoning_effort() {
            return false;
        }
        let layers = self.config_layer_stack.layers_high_to_low();
        let saved_model = layers.iter()
            .filter(|layer| !is_session_layer(&layer.name))
            .find_map(|layer| layer.config.get("model").and_then(TomlValue::as_str));
        saved_model != Some(model)
    }

    pub async fn rebuild_preserving_session_layers(
        &self,
        refreshed_config: &Config,
    ) -> std::io::Result<Self> {
        let baseline = if self.config_lock_toml.is_some() { self } else { refreshed_config };
        let mut layers = baseline
            .config_layer_stack
            .get_layers(
                ConfigLayerStackOrdering::LowestPrecedenceFirst,
                /*include_disabled*/ true,
            )
            .into_iter()
            .filter(|layer| !is_session_layer(&layer.name))
            .cloned()
            .collect::<Vec<_>>();
        layers.extend(
            self.config_layer_stack
                .get_layers(
                    ConfigLayerStackOrdering::LowestPrecedenceFirst,
                    /*include_disabled*/ true,
                )
                .into_iter()
                .filter(|layer| is_session_layer(&layer.name))
                .cloned(),
        );
        layers.sort_by_key(|layer| layer.name.precedence());

        let config_layer_stack = ConfigLayerStack::new(
            layers,
            refreshed_config.config_layer_stack.requirements().clone(),
            refreshed_config
                .config_layer_stack
                .requirements_toml()
                .clone(),
        )?
        .with_project_discovery_from(&refreshed_config.config_layer_stack)
        .with_user_and_project_exec_policy_rules_ignored(
            refreshed_config
                .config_layer_stack
                .ignore_user_and_project_exec_policy_rules(),
        );
        let cfg: ConfigToml = config_layer_stack
            .effective_config()
            .try_into()
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let mut rebuilt = Self::load_config_with_layer_stack(
            LOCAL_FS.as_ref(),
            cfg,
            ConfigOverrides {
                cwd: Some(self.cwd.to_path_buf()),
                ..self.session_config_overrides.as_ref().clone()
            },
            self.persisted_permission_profile.clone(),
            refreshed_config.codex_home.clone(),
            config_layer_stack,
            /*ignore_project_config*/ false,
        )
        .await?;
        if self.config_lock_toml.is_some() {
            rebuilt.config_lock_toml = self.config_lock_toml.clone();
            rebuilt.config_lock_allow_codex_version_mismatch =
                self.config_lock_allow_codex_version_mismatch;
            rebuilt.config_lock_save_fields_resolved_from_model_catalog =
                self.config_lock_save_fields_resolved_from_model_catalog;
            rebuilt.config_lock_user_config_file = refreshed_config
                .writable_user_config_file()
                .or(self.config_lock_user_config_file.as_ref())
                .cloned();
        }
        Ok(rebuilt)
    }

    pub(crate) fn writable_user_config_file(&self) -> Option<&AbsolutePathBuf> {
        if self.config_lock_toml.is_some() {
            self.config_lock_user_config_file.as_ref()
        } else {
            self.config_layer_stack.get_user_config_file()
        }
    }

    /// This is the preferred way to create an instance of [Config].
    pub async fn load_with_cli_overrides(
        cli_overrides: Vec<(String, TomlValue)>,
    ) -> std::io::Result<Self> {
        ConfigBuilder::default()
            .cli_overrides(cli_overrides)
            .build()
            .await
    }

    /// Load a default configuration when user config files are invalid.
    pub async fn load_default_with_cli_overrides(
        cli_overrides: Vec<(String, TomlValue)>,
    ) -> std::io::Result<Self> {
        let codex_home = find_codex_home_async().await?;
        Self::load_default_with_cli_overrides_for_codex_home(
            codex_home.to_path_buf(),
            cli_overrides,
        )
        .await
    }

    /// Load a default configuration for a specific Codex home without reading
    /// user, project, or system config layers.
    pub async fn load_default_with_cli_overrides_for_codex_home(
        codex_home: PathBuf,
        cli_overrides: Vec<(String, TomlValue)>,
    ) -> std::io::Result<Self> {
        let mut merged = toml::Value::try_from(ConfigToml::default()).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("failed to serialize default config: {e}"),
            )
        })?;
        let codex_home = AbsolutePathBuf::from_absolute_path_checked(codex_home)?;
        let cli_layer = codex_config::loader::resolve_relative_paths_in_config_toml(
            codex_config::build_cli_overrides_layer(&cli_overrides)?,
            codex_home.as_path(),
        )?;
        codex_config::merge_toml_values(&mut merged, &cli_layer);
        let config_toml = deserialize_config_toml_with_base(merged, &codex_home)?;
        let stack = if cli_overrides.is_empty() {
            ConfigLayerStack::default()
        } else {
            ConfigLayerStack::new(
                vec![ConfigLayerEntry::new(ConfigLayerSource::SessionFlags, cli_layer)],
                Default::default(),
                Default::default(),
            )?
        };
        Self::load_config_with_layer_stack(
            LOCAL_FS.as_ref(),
            config_toml,
            ConfigOverrides::default(),
            /*persisted_permission_profile*/ None,
            codex_home,
            stack,
            /*ignore_project_config*/ false,
        )
        .await
    }
    /// This is a secondary way of creating [Config], which is appropriate when
    /// the harness is meant to be used with a specific configuration that
    /// ignores user settings. For example, the `codex exec` subcommand is
    /// designed to use [AskForApproval::Never] exclusively.
    ///
    /// Further, [ConfigOverrides] contains some options that are not supported
    /// in [ConfigToml], such as `cwd` and `codex_self_exe`.
    pub async fn load_with_cli_overrides_and_harness_overrides(
        cli_overrides: Vec<(String, TomlValue)>,
        harness_overrides: ConfigOverrides,
    ) -> std::io::Result<Self> {
        ConfigBuilder::default()
            .cli_overrides(cli_overrides)
            .harness_overrides(harness_overrides)
            .build()
            .await
    }
}

fn is_session_layer(source: &ConfigLayerSource) -> bool {
    matches!(source, ConfigLayerSource::SessionFlags)
}

/// Partially loaded config plus the layer stack used to derive it.
///
/// This is intended for startup paths that must inspect raw config before a
/// full [`Config`] can be constructed, but still need access to managed
/// requirements loaded with the config layers.
pub struct ConfigTomlLoadResult {
    pub config_toml: ConfigToml,
    pub config_layer_stack: ConfigLayerStack,
}

/// Loads the partially merged config together with the layer stack used to
/// derive it, before constructing a full [`Config`].
pub async fn load_config_toml_with_layer_stack(
    codex_home: &Path,
    cwd: Option<&AbsolutePathBuf>,
    cli_overrides: Vec<(String, TomlValue)>,
    options: impl Into<ConfigLoadOptions>,
) -> std::io::Result<ConfigTomlLoadResult> {
    let mut options = options.into();
    let candidate = options.cloud_config_bundle.for_load();
    options.cloud_config_bundle = candidate.clone();
    let config_layer_stack = load_config_layers_state(
        LOCAL_FS.as_ref(),
        codex_home,
        cwd.cloned(),
        &cli_overrides,
        options,
        &codex_config::NoopThreadConfigLoader,
    )
    .await
    .inspect_err(|_| candidate.reject_loaded_candidate())?;

    let cfg = {
        // Keep the startup base for any relative path not resolved by its layer.
        let _guard = AbsolutePathBufGuard::new(codex_home);
        config_layer_stack.deserialize_effective_config()
    }
    .inspect_err(|err| {
        candidate.reject_loaded_candidate();
        tracing::error!(target: "codex_core::config", "Failed to deserialize overridden config: {err}");
    })?;

    Ok(ConfigTomlLoadResult {
        config_toml: cfg,
        config_layer_stack,
    })
}

pub fn deserialize_config_toml_with_base(
    root_value: TomlValue,
    config_base_dir: &Path,
) -> std::io::Result<ConfigToml> {
    // This guard ensures that any relative paths that is deserialized into an
    // [AbsolutePathBuf] is resolved against `config_base_dir`.
    let _guard = AbsolutePathBufGuard::new(config_base_dir);
    root_value
        .try_into()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}
