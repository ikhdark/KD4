//! Building a Config from the on-disk layers plus caller overrides.

use codex_config::CONFIG_TOML_FILE;
use codex_config::CloudConfigBundleLoader;
use codex_config::ConfigLayerEntry;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::config_toml::ConfigToml;
use codex_config::loader::load_config_layers_state;
use codex_exec_server::LOCAL_FS;
use codex_protocol::config_types::Personality;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use std::path::Path;
use std::path::PathBuf;
use toml::Value as TomlValue;

use super::Config;
use super::ConfigLoadOptions;
use super::LoaderOverrides;
use super::PermissionProfileSnapshot;
use super::find_codex_home_async;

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
    pub base_instructions: Option<String>,
    pub developer_instructions: Option<String>,
    pub personality: Option<Personality>,
    pub show_raw_agent_reasoning: Option<bool>,
    pub bypass_hook_trust: Option<bool>,
    /// Additional workspace roots for this session.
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
        )
        .await?;
        // Each layer has resolved paths relative to its own configuration source.
        let config_toml: ConfigToml = config_layer_stack.deserialize_effective_config()?;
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
    /// The file that receives edits of the user's settings.
    pub fn user_config_file_to_edit(&self) -> AbsolutePathBuf {
        self.config_layer_stack
            .get_user_config_file()
            .cloned()
            .unwrap_or_else(|| self.codex_home.join(CONFIG_TOML_FILE))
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
}

/// Loads the merged raw config for startup steps that come before the cloud
/// config bundle and thus before a full [`Config`].
pub async fn load_bootstrap_config_toml(
    codex_home: &Path,
    cwd: AbsolutePathBuf,
    cli_overrides: &[(String, TomlValue)],
    loader_overrides: LoaderOverrides,
    strict_config: bool,
) -> std::io::Result<ConfigToml> {
    let config_layer_stack = load_config_layers_state(
        LOCAL_FS.as_ref(),
        codex_home,
        Some(cwd),
        cli_overrides,
        ConfigLoadOptions {
            loader_overrides,
            strict_config,
            cloud_config_bundle: CloudConfigBundleLoader::default(),
        },
    )
    .await?;

    // Keep the startup base for any relative path not resolved by its layer.
    let _guard = AbsolutePathBufGuard::new(codex_home);
    config_layer_stack
        .deserialize_effective_config()
        .inspect_err(|err| {
            tracing::error!(target: "codex_core::config", "Failed to deserialize overridden config: {err}");
        })
}

pub fn deserialize_config_toml_with_base(
    mut root_value: TomlValue,
    config_base_dir: &Path,
) -> std::io::Result<ConfigToml> {
    // This guard ensures that any relative paths that is deserialized into an
    // [AbsolutePathBuf] is resolved against `config_base_dir`.
    let _guard = AbsolutePathBufGuard::new(config_base_dir);
    codex_config::remove_ignored_top_level(&mut root_value);
    root_value
        .try_into()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}
