mod layer_io;
mod project;
mod relative_paths;
mod system_paths;

use self::layer_io::LoadedConfigLayers;
use self::layer_io::load_config_toml_for_required_layer;
pub use self::layer_io::load_requirements_toml;
use self::layer_io::load_user_config_layer;
use self::project::load_project_layers;
use self::project::merge_project_discovery_layer;
use self::project::project_trust_context;
pub use self::project::project_trust_key;
#[doc(hidden)]
pub use self::relative_paths::resolve_relative_paths_in_config_toml;
pub use self::system_paths::system_config_toml_file;
use self::system_paths::system_config_toml_file_with_overrides;
use self::system_paths::system_requirements_toml_file_with_overrides;
use crate::CONFIG_TOML_FILE;
use crate::CloudConfigBundleLayers;
use crate::ConfigLayerSource;
use crate::RequirementsLayerEntry;
use crate::compose_requirements;
use crate::config_requirements::RequirementSource;
use crate::diagnostics::ConfigPathSegment;
use crate::diagnostics::config_error_for_layered_path;
use crate::diagnostics::deserialize_layered_config;
use crate::diagnostics::io_error_from_config_error;
use crate::overrides::build_cli_overrides_layer;
use crate::overrides::cli_overrides_need_merged_validation;
use crate::overrides::validate_surviving_cli_overrides;
use crate::project_root_markers::default_project_root_markers;
use crate::project_root_markers::project_root_markers_from_config;
use crate::state::ConfigLayerEntry;
use crate::state::ConfigLayerStack;
use crate::state::ConfigLoadOptions;
use crate::state::ProjectDiscoveryContext;
use crate::thread_config::ThreadConfigContext;
use crate::thread_config::ThreadConfigLoader;
use codex_file_system::ExecutorFileSystem;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use serde::Deserialize;
use std::io;
use std::path::Path;
use toml::Value as TomlValue;

/// To build up the set of admin-enforced constraints, requirements layers are
/// collected in ascending precedence order, matching config layers, and then
/// composed with config-style TOML merging plus field-specific handling for
/// hooks, rules, deny-read permissions, and remote sandbox config:
///
/// - cloud baseline requirements
/// - system    `%ProgramData%\OpenAI\Codex\requirements.toml`
/// - legacy enterprise cloud requirements
/// - cloud system overlay requirements
/// - legacy:   managed_config.toml reinterpreted as requirements.toml
///
/// For backwards compatibility, we also load from
/// `managed_config.toml` and map it to `requirements.toml`.
///
/// Configuration is built up from multiple layers in the following order:
///
/// - cloud baseline config
/// - system    `%ProgramData%\OpenAI\Codex\config.toml`
/// - legacy enterprise cloud config
/// - cloud system overlay config
/// - user      `${CODEX_HOME}/config.toml`
/// - profile   `${CODEX_HOME}/<name>.config.toml`, when selected
/// - cwd       `${PWD}/config.toml` (loaded but disabled when the directory is untrusted)
/// - tree      parent directories up to root looking for `./.codex/config.toml` (loaded but disabled when untrusted)
/// - repo      `$(git rev-parse --show-toplevel)/.codex/config.toml` (loaded but disabled when untrusted)
/// - runtime   e.g., --config flags, model selector in UI
/// - legacy    managed_config.toml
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
    options: impl Into<ConfigLoadOptions>,
    thread_config_loader: &dyn ThreadConfigLoader,
) -> io::Result<ConfigLayerStack> {
    let ConfigLoadOptions {
        loader_overrides: overrides,
        strict_config,
        cloud_config_bundle,
    } = options.into();
    let active_user_profile = overrides.user_config_profile.clone();
    let ignore_managed_requirements = overrides.ignore_managed_requirements;
    let ignore_user_config = overrides.ignore_user_config;
    let ignore_user_and_project_exec_policy_rules =
        overrides.ignore_user_and_project_exec_policy_rules;
    let thread_config_context = ThreadConfigContext {
        thread_id: None,
        cwd: cwd.clone(),
    };
    let mut thread_layers_future = thread_config_loader.load_config_layers(thread_config_context);
    let early_layers = async {
        let mut requirements_layers = Vec::new();
        let mut system_requirements_layer = None;
        let mut cloud_layers = CloudConfigBundleLayers::default();

        if !ignore_managed_requirements {
            if let Some(layers) = cloud_config_bundle
                .load_layers(codex_home, /*strict_config*/ true)
                .await?
            {
                cloud_layers = layers;
            }

            // Honor the system requirements.toml location.
            let requirements_toml_file = system_requirements_toml_file_with_overrides(&overrides)?;
            system_requirements_layer = load_requirements_toml(fs, &requirements_toml_file).await?;
        }

        let CloudConfigBundleLayers {
            baseline_config,
            enterprise_managed_config,
            system_overlay_config,
            baseline_requirements,
            enterprise_managed_requirements,
            system_overlay_requirements,
        } = cloud_layers;
        let loaded_config_layers =
            layer_io::load_config_layers_internal(fs, overrides.clone())
                .await?;
        if !ignore_managed_requirements {
            requirements_layers.extend(baseline_requirements);
            requirements_layers.extend(system_requirements_layer);
            requirements_layers.extend(enterprise_managed_requirements);
            requirements_layers.extend(system_overlay_requirements);
            // Continue to support the legacy `managed_config.toml` locations as
            // requirements layers for backwards compatibility.
            requirements_layers.extend(requirements_layers_from_legacy_scheme(
                &loaded_config_layers,
            )?);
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
        Ok::<_, io::Error>((
            baseline_config, enterprise_managed_config, system_overlay_config,
            loaded_config_layers, config_requirements_toml,
        ))
    };
    tokio::pin!(early_layers);
    let (early, thread_result) = tokio::select! {
        biased;
        early = &mut early_layers => (early, None),
        remote = &mut thread_layers_future => (early_layers.await, Some(remote)),
    };
    // The early phase originally finished before the remote load was polled.
    // Keep its precedence while allowing those independent operations to overlap.
    let (
        baseline_config, enterprise_managed_config, system_overlay_config,
        loaded_config_layers, config_requirements_toml,
    ) = early?;
    let thread_layers_future = async move {
        match thread_result {
            Some(result) => result,
            None => thread_layers_future.await,
        }
    };
    let local_layers_future = async {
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
        let system_config_toml_file = system_config_toml_file_with_overrides(&overrides)?;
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
        layers.extend(baseline_config);
        layers.push(system_layer);
        layers.extend(enterprise_managed_config);
        layers.extend(system_overlay_config);

        // Add the base user config layer. When profile-v2 is selected, add the
        // profile config as a second user layer on top so the profile only needs to
        // contain overrides.
        let active_user_file = overrides.user_config_path(codex_home)?;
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
        // The legacy managed layer authoritatively overrides CLI and user
        // settings. Resolve it once and reuse it for discovery and the final stack.
        let LoadedConfigLayers { managed_config } = loaded_config_layers;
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
            let base_dir = AbsolutePathBuf::from_absolute_path(managed_parent)?;
            Some(ConfigLayerEntry::new_with_raw_toml(
                ConfigLayerSource::LegacyManagedConfigTomlFromFile { file: config.file },
                managed_config,
                config.raw_toml,
                base_dir,
            ))
        } else {
            None
        };

        let mut startup_warnings = None;
        let mut project_discovery = None;
        if let Some(cwd) = cwd {
            let mut merged_so_far = TomlValue::Table(toml::map::Map::new());
            let discovery_layers = || layers.iter().chain(cli_layer.iter()).chain(managed_layer.iter());
            for layer in discovery_layers().filter(|layer| !layer.is_disabled()) {
                merge_project_discovery_layer(&mut merged_so_far, &layer.config);
            }

            let project_root_markers = project_root_markers_from_config(&merged_so_far)
                .map_err(|err| {
                    let mut path = vec![ConfigPathSegment::Key("project_root_markers")];
                    if let Some(entries) = merged_so_far
                        .get("project_root_markers")
                        .and_then(TomlValue::as_array)
                        && let Some(index) = entries.iter().position(|entry| !entry.is_str())
                    {
                        path.push(ConfigPathSegment::Index(index));
                    }
                    match config_error_for_layered_path(
                        discovery_layers().rev(),
                        None,
                        &path,
                        "project_root_markers must be an array of strings",
                        CONFIG_TOML_FILE,
                    ) {
                        Some(diagnostic) => io_error_from_config_error(
                            io::ErrorKind::InvalidData,
                            diagnostic,
                            /*source*/ None,
                        ),
                        None => err,
                    }
                })?
                .unwrap_or_else(default_project_root_markers);
            let projects = {
                let _guard = AbsolutePathBufGuard::new(codex_home);
                merged_so_far
                    .get("projects")
                    .cloned()
                    .map(|value| {
                        deserialize_layered_config(
                            value,
                            || discovery_layers().rev(),
                            Some("projects"),
                            None,
                        )
                    })
                    .transpose()?
                    .unwrap_or_default()
            };
            let project_trust_context = project_trust_context(
                fs,
                projects,
                &cwd,
                &project_root_markers,
                &active_user_file,
            )
            .await?;
            let project_layers = load_project_layers(
                fs,
                &cwd,
                &project_trust_context.project_root,
                &project_trust_context,
                codex_home,
                strict_config,
            )
            .await?;
            let active_project_lookup_keys =
                project_trust_context.active_project_lookup_keys_for_cwd(&cwd);
            project_discovery = Some(
                ProjectDiscoveryContext::new(
                    cwd.clone(),
                    project_trust_context.project_root.clone(),
                    project_root_markers,
                    project_trust_context.checkout_root.clone(),
                    project_trust_context.repo_root.clone(),
                    fs,
                )
                .with_active_project_lookup_keys(active_project_lookup_keys)
                .with_project_root_marker(project_trust_context.has_project_root_marker),
            );
            layers.extend(project_layers.layers);
            startup_warnings = Some(project_layers.startup_warnings);
        }

        // Add a layer for runtime overrides from the CLI or UI, if any exist.
        layers.extend(cli_layer);

        Ok::<_, io::Error>((
            layers,
            startup_warnings,
            project_discovery,
            cli_needs_merged_validation,
            managed_layer,
        ))
    };
    // A local failure must still wait for the thread result so remote errors keep
    // precedence. A thread failure, however, can drop pending local discovery.
    let (thread_config_layers, local_layers) = tokio::try_join!(
        biased;
        async { thread_layers_future.await.map_err(io::Error::other) },
        async { Ok::<_, io::Error>(local_layers_future.await) },
    )?;
    let (mut layers, startup_warnings, project_discovery, cli_needs_merged_validation, managed_layer) =
        local_layers?;

    for thread_config_layer in thread_config_layers {
        insert_layer_by_precedence(&mut layers, thread_config_layer);
    }

    layers.extend(managed_layer);

    let mut config_layer_stack = ConfigLayerStack::new(
        layers,
        config_requirements_toml.clone().try_into()?,
        config_requirements_toml.into_toml(),
    )?
    .with_user_and_project_exec_policy_rules_ignored(ignore_user_and_project_exec_policy_rules);
    if cli_needs_merged_validation {
        validate_surviving_cli_overrides(&config_layer_stack)?;
    }
    if let Some(project_discovery) = project_discovery {
        config_layer_stack = config_layer_stack.with_project_discovery(project_discovery);
    }
    Ok(match startup_warnings {
        Some(startup_warnings) => config_layer_stack.with_startup_warnings(startup_warnings),
        None => config_layer_stack,
    })
}

fn insert_layer_by_precedence(layers: &mut Vec<ConfigLayerEntry>, layer: ConfigLayerEntry) {
    match layers
        .iter()
        .position(|existing| existing.name.precedence() > layer.name.precedence())
    {
        Some(index) => layers.insert(index, layer),
        None => layers.push(layer),
    }
}

fn requirements_layers_from_legacy_scheme(
    loaded_config_layers: &LoadedConfigLayers,
) -> io::Result<Vec<RequirementsLayerEntry>> {
    let Some(config) = &loaded_config_layers.managed_config else {
        return Ok(Vec::new());
    };
    let fields = ["approval_policy"].into_iter()
        .filter_map(|key| config.managed_config.get(key).map(|value| (key.to_owned(), value.clone())))
        .collect();
    let legacy_config: LegacyManagedConfigToml = TomlValue::Table(fields)
        .try_into().map_err(|err: toml::de::Error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Failed to parse config requirements as TOML: {err}"),
            )
        })?;
    Ok(vec![RequirementsLayerEntry::from_toml_value(
        RequirementSource::LegacyManagedConfigTomlFromFile { file: config.file.clone() },
        legacy_requirements_to_toml_value(legacy_config)?,
    )])
}

fn legacy_requirements_to_toml_value(legacy: LegacyManagedConfigToml) -> io::Result<TomlValue> {
    let LegacyManagedConfigToml {
        approval_policy,
    } = legacy;
    let mut table = toml::map::Map::new();
    if let Some(approval_policy) = approval_policy {
        table.insert(
            "allowed_approval_policies".to_string(),
            toml_value_from_serializable(vec![approval_policy])?,
        );
    }
    Ok(TomlValue::Table(table))
}

fn toml_value_from_serializable<T: serde::Serialize>(value: T) -> io::Result<TomlValue> {
    TomlValue::try_from(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// The legacy mechanism for specifying admin-enforced configuration is to read
/// from `%ProgramData%\OpenAI\Codex\managed_config.toml`, which has the same
/// structure as `config.toml` where fields like `approval_policy` can specify
/// exactly one value rather than a list of allowed values.
///
/// If present, re-interpret `managed_config.toml` as a `requirements.toml`
/// where each specified field is treated as a constraint. Most fields allow
/// only the specified value.
#[derive(Deserialize, Debug, Clone, Default, PartialEq)]
struct LegacyManagedConfigToml {
    approval_policy: Option<AskForApproval>,
}
