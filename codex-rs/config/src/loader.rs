//! The order in which config layers are acquired, validated and stacked.

mod layer_io;
mod managed_requirements;
pub(crate) mod options;
mod project;
mod relative_paths;
mod system_paths;

use self::layer_io::load_config_toml_for_required_layer;
use crate::loader::managed_requirements::load_requirements_toml;
use self::layer_io::load_user_config_layer;
pub use self::project::project_trust_key;
#[doc(hidden)]
pub use self::relative_paths::resolve_relative_paths_in_config_toml;
use self::system_paths::system_config_toml_file;
use self::system_paths::system_requirements_toml_file;
use crate::CONFIG_TOML_FILE;
use crate::ConfigLayerSource;
use crate::compose_requirements;
use crate::overrides::build_cli_overrides_layer;
use crate::overrides::cli_overrides_need_merged_validation;
use crate::overrides::validate_surviving_cli_overrides;
use crate::state::ConfigLayerEntry;
use crate::state::ConfigLayerStack;
use crate::unknown_settings::unknown_settings_warning;
use crate::loader::options::ConfigLoadOptions;
use codex_file_system::ExecutorFileSystem;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use std::io;
use std::path::Path;
use toml::Value as TomlValue;
use managed_requirements::requirements_from_managed_config;
use crate::loader::project::boundary::discover_project_layers;

/// To build up the set of admin-enforced constraints, requirements layers are
/// collected in ascending precedence order, matching config layers, and then
/// composed with config-style TOML merging plus field-specific handling for
/// hooks, rules, and remote sandbox config:
///
/// - cloud baseline requirements
/// - system    `%ProgramData%\OpenAI\Codex\requirements.toml`
/// - enterprise cloud requirements
/// - cloud system overlay requirements
/// - `managed_config.toml`, whose `approval_policy` is the only one allowed
///
/// Configuration is built up from multiple layers in the following order:
///
/// - cloud baseline config
/// - system    `%ProgramData%\OpenAI\Codex\config.toml`
/// - enterprise cloud config
/// - cloud system overlay config
/// - user      `${CODEX_HOME}/config.toml`
/// - profile   `${CODEX_HOME}/<name>.config.toml`, when selected
/// - cwd       `${PWD}/config.toml` (loaded but disabled when the directory is untrusted)
/// - tree      parent directories up to root looking for `./.codex/config.toml` (loaded but disabled when untrusted)
/// - repo      `$(git rev-parse --show-toplevel)/.codex/config.toml` (loaded but disabled when untrusted)
/// - runtime   e.g., --config flags, model selector in UI
/// - managed   managed_config.toml
///
/// See https://developers.openai.com/codex/security for details.
///
/// When loading the config stack for a thread, there should be a `cwd`
/// associated with it such that `cwd` should be `Some(...)`. Only for
/// thread-agnostic config loading (e.g., for the app server's `/config`
/// endpoint) should `cwd` be `None`.
#[allow(clippy::too_many_arguments)]
pub async fn load_config_layers_state(
    fs: &dyn ExecutorFileSystem,
    codex_home: &Path,
    cwd: Option<AbsolutePathBuf>,
    cli_overrides: &[(String, TomlValue)],
    options: ConfigLoadOptions,
) -> io::Result<ConfigLayerStack> {
    let ConfigLoadOptions {
        loader_overrides: overrides,
        strict_config,
        cloud_config_bundle,
    } = options;
    let active_user_profile = overrides.user_config_profile.clone();
    let ignore_user_config = overrides.ignore_user_config;
    let ignore_user_and_project_exec_policy_rules =
        overrides.ignore_user_and_project_exec_policy_rules;
    let mut requirements_layers = Vec::new();

    let cloud_layers = cloud_config_bundle
        .load_layers(codex_home)
        .await?
        .unwrap_or_default();

    // Honor the system requirements.toml location.
    let system_requirements_layer =
        load_requirements_toml(fs, &system_requirements_toml_file()?).await?;

    let managed_config = layer_io::load_managed_config(fs).await?;
    requirements_layers.extend(cloud_layers.baseline_requirements);
    requirements_layers.extend(system_requirements_layer);
    requirements_layers.extend(cloud_layers.enterprise_managed_requirements);
    requirements_layers.extend(cloud_layers.system_overlay_requirements);
    if let Some(managed_config) = &managed_config {
        requirements_layers.push(requirements_from_managed_config(managed_config)?);
    }

    // Hook-directory identity can consult the local filesystem. Do not
    // block an async worker or let cancellations multiply blocking work.
    static COMPOSE_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let config_requirements_toml = if requirements_layers.is_empty() {
        Default::default()
    } else {
        let permit = COMPOSE_SLOTS.acquire().await.map_err(io::Error::other)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            compose_requirements(requirements_layers)
        }).await.map_err(io::Error::other)??.unwrap_or_default()
    };

    let mut layers = Vec::<ConfigLayerEntry>::new();

    let mut cli_needs_merged_validation = false;
    let cli_overrides_layer = if cli_overrides.is_empty() {
        None
    } else {
        let cli_overrides_layer = build_cli_overrides_layer(cli_overrides)?;
        let base_dir = cwd
            .as_ref()
            .map(AbsolutePathBuf::as_path)
            .unwrap_or(codex_home);
        if strict_config {
            cli_needs_merged_validation =
                cli_overrides_need_merged_validation(&cli_overrides_layer, base_dir)?;
        }
        Some(resolve_relative_paths_in_config_toml(
            cli_overrides_layer,
            base_dir,
        )?)
    };

    // Include an entry for the "system" config folder, loading its config.toml,
    // if it exists.
    let system_config_toml_file = system_config_toml_file()?;
    let system_layer = load_config_toml_for_required_layer(
        fs,
        &system_config_toml_file,
        /*strict_config*/ true,
        |config_toml| {
            ConfigLayerEntry::new(
                ConfigLayerSource::System {
                    file: system_config_toml_file.clone(),
                },
                config_toml,
            )
        },
    )
    .await?;
    layers.extend(cloud_layers.baseline_config);
    layers.push(system_layer);
    layers.extend(cloud_layers.enterprise_managed_config);
    layers.extend(cloud_layers.system_overlay_config);

    // Add the base user config layer. When a profile is selected, add the
    // profile config as a second user layer on top so the profile only needs to
    // contain overrides.
    let active_user_file = overrides.user_config_path(codex_home);
    let base_user_file =
        AbsolutePathBuf::resolve_path_against_base(CONFIG_TOML_FILE, codex_home);
    let base_user_layer = load_user_config_layer(
        fs,
        &base_user_file,
        /*profile*/ None,
        ignore_user_config,
        strict_config,
    )
    .await?;
    layers.push(base_user_layer);

    if active_user_file != base_user_file {
        // Without its file the run would use other settings than the ones
        // selected, and a later settings edit would create the file.
        if let Some(profile) = &active_user_profile
            && let Err(err) = fs.get_metadata(&PathUri::from_abs_path(&active_user_file)).await
            && err.kind() == io::ErrorKind::NotFound
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Profile `{profile}` does not exist: {} was not found", active_user_file.display()),
            ));
        }
        layers.push(
            load_user_config_layer(
                fs,
                &active_user_file,
                active_user_profile.as_ref(),
                ignore_user_config,
                strict_config,
            )
            .await?,
        );
    }

    let cli_layer = cli_overrides_layer
        .map(|config| ConfigLayerEntry::new(ConfigLayerSource::SessionFlags, config));
    // The managed layer authoritatively overrides CLI and user
    // settings. Resolve it once and reuse it for discovery and the final stack.
    let managed_layer = if let Some(config) = managed_config {
        let managed_parent = config.file.as_path().parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Managed config file {} has no parent directory",
                    config.file.as_path().display()
                ),
            )
        })?;
        let managed_config =
            resolve_relative_paths_in_config_toml(config.managed_config, managed_parent)?;
        Some(ConfigLayerEntry::new_with_raw_toml(
            ConfigLayerSource::ManagedConfigToml { file: config.file },
            managed_config,
            config.raw_toml,
        ))
    } else {
        None
    };

    let (mut startup_warnings, project_discovery) = discover_project_layers(
        fs,
        codex_home,
        cwd,
        strict_config,
        &mut layers,
        active_user_file,
        &cli_layer,
        &managed_layer,
    )
    .await?;

    // The layers so far whose unknown settings are not refused already.
    startup_warnings.extend(
        layers
            .iter()
            .filter(|layer| {
                matches!(layer.name, ConfigLayerSource::User { .. } | ConfigLayerSource::Project { .. })
            })
            .filter_map(unknown_settings_warning),
    );

    // Add a layer for runtime overrides from the CLI or UI, if any exist.
    layers.extend(cli_layer);
    layers.extend(managed_layer);

    let mut config_layer_stack = ConfigLayerStack::new(
        layers,
        config_requirements_toml.clone().try_into()?,
        config_requirements_toml.into_toml(),
    )?
    .with_user_and_project_exec_policy_rules_ignored(ignore_user_and_project_exec_policy_rules)
    .with_startup_warnings(startup_warnings);
    if cli_needs_merged_validation {
        validate_surviving_cli_overrides(&config_layer_stack)?;
    }
    if let Some(project_discovery) = project_discovery {
        config_layer_stack = config_layer_stack.with_project_discovery(project_discovery);
    }
    Ok(config_layer_stack)
}
