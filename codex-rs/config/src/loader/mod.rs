mod layer_io;

use self::layer_io::LoadedConfigLayers;
use crate::CONFIG_TOML_FILE;
use crate::CloudConfigBundleLayers;
use crate::ConfigLayerSource;
use crate::ProfileV2Name;
use crate::RequirementsLayerEntry;
use crate::compose_requirements;
use crate::config_requirements::RequirementSource;
use crate::config_requirements::SandboxModeRequirement;
use crate::config_toml::ConfigToml;
use crate::config_toml::ProjectConfig;
use crate::config_toml::ProjectLookup;
use crate::config_toml::normalize_project_lookup_key;
use crate::config_toml::normalized_project_lookup_keys;
use crate::diagnostics::ConfigError;
use crate::diagnostics::ConfigPathSegment;
use crate::diagnostics::config_error_for_layered_path;
use crate::diagnostics::config_error_from_toml;
use crate::diagnostics::deserialize_layered_config;
use crate::diagnostics::io_error_from_config_error;
use crate::merge::is_multi_agent_v2_feature_path;
use crate::overrides::build_cli_overrides_layer;
use crate::project_root_markers::default_project_root_markers;
use crate::project_root_markers::project_root_markers_from_config;
use crate::state::ConfigLayerEntry;
use crate::state::ConfigLayerStack;
use crate::state::ConfigLoadOptions;
use crate::state::LoaderOverrides;
use crate::state::ProjectDiscoveryContext;
use crate::strict_config::config_error_from_ignored_config_layer_toml_value_fields;
use crate::strict_config::ignored_config_toml_value_field;
use crate::strict_config::unknown_feature_toml_value_field;
use crate::thread_config::ThreadConfigContext;
use crate::thread_config::ThreadConfigLoader;
use codex_file_system::ExecutorFileSystem;
use codex_git_utils::resolve_root_git_project_for_trust_from_checkout;
use codex_protocol::config_types::SandboxMode;
use codex_protocol::config_types::TrustLevel;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use toml::Value as TomlValue;

const DEFAULT_PROGRAM_DATA_DIR_WINDOWS: &str = r"C:\ProgramData";

// Project-local config comes from repository contents, so it should not get to
// choose where a user's credentials are sent or which local commands are run.
// These settings are still supported from user, system, managed, and runtime
// config layers.
const PROJECT_LOCAL_CONFIG_DENYLIST: &[&str] = &[
    "openai_base_url",
    "chatgpt_base_url",
    "apps_mcp_product_sku",
    "model_provider",
    "model_providers",
    "notify",
    "profile",
    "profiles",
    "otel",
];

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
                .load_layers(codex_home, strict_config)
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
            layer_io::load_config_layers_internal(fs, overrides.clone(), strict_config)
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
            strict_config,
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
        if let Some(active_user_profile) = active_user_profile.as_ref()
            && let Some(base_user_config) = base_user_layer.config.as_table()
        {
            let legacy_profile_is_selected = base_user_config
                .get("profile")
                .and_then(TomlValue::as_str)
                .is_some_and(|profile| profile == active_user_profile.as_str());
            let legacy_profile_table_exists = base_user_config
                .get("profiles")
                .and_then(TomlValue::as_table)
                .is_some_and(|profiles| profiles.contains_key(active_user_profile.as_str()));
            if legacy_profile_is_selected || legacy_profile_table_exists {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "--profile `{active_user_profile}` cannot be used while {} contains legacy `profile = \"{active_user_profile}\"` or `[profiles.{active_user_profile}]` config; move those settings into {} and remove the legacy profile selector/table. See https://developers.openai.com/codex/config-advanced#profiles for more information.",
                        base_user_file.as_path().display(),
                        active_user_file.as_path().display()
                    ),
                ));
            }
        }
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

async fn load_user_config_layer(
    fs: &dyn ExecutorFileSystem,
    user_file: &AbsolutePathBuf,
    profile: Option<&ProfileV2Name>,
    ignore_user_config: bool,
    strict_config: bool,
) -> io::Result<ConfigLayerEntry> {
    let profile = profile.map(ToString::to_string);
    if ignore_user_config {
        return Ok(ConfigLayerEntry::new_disabled(
            ConfigLayerSource::User {
                file: user_file.clone(),
                profile,
            },
            TomlValue::Table(toml::map::Map::new()),
            "User configuration is ignored for this session.",
        ));
    }

    load_config_toml_for_required_layer(fs, user_file, strict_config, |config_toml| {
        ConfigLayerEntry::new(
            ConfigLayerSource::User {
                file: user_file.clone(),
                profile: profile.clone(),
            },
            config_toml,
        )
    })
    .await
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

/// Attempts to load a config.toml file from `config_toml`.
/// - If the file exists and is valid TOML, passes the parsed `toml::Value` to
///   `create_entry` and returns the resulting layer entry.
/// - If the file does not exist, uses an empty `Table` with `create_entry` and
///   returns the resulting layer entry.
/// - If there is an error reading the file or parsing the TOML, returns an
///   error.
async fn load_config_toml_for_required_layer(
    fs: &dyn ExecutorFileSystem,
    toml_file: &AbsolutePathBuf,
    strict_config: bool,
    create_entry: impl FnOnce(TomlValue) -> ConfigLayerEntry,
) -> io::Result<ConfigLayerEntry> {
    let toml_file_uri = PathUri::from_abs_path(toml_file);
    let mut raw_source = None;
    let toml_value = match fs.read_file_text(&toml_file_uri, /*sandbox*/ None).await {
        Ok(contents) => {
            let config_parent = toml_file.as_path().parent().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Config file {} has no parent directory",
                        toml_file.as_path().display()
                    ),
                )
            })?;
            let config: TomlValue = toml::from_str(&contents).map_err(|err| {
                let config_error =
                    config_error_from_toml(toml_file.as_path(), &contents, err.clone());
                io_error_from_config_error(io::ErrorKind::InvalidData, config_error, Some(err))
            })?;
            let config = migrate_config_toml(config, toml_file.as_path())?;
            if strict_config {
                validate_config_toml_strictly(
                    toml_file.as_path(),
                    &contents,
                    &config,
                    config_parent,
                )?;
            }
            let resolved = resolve_relative_paths_in_config_toml(config, config_parent)?;
            raw_source = Some((
                contents,
                AbsolutePathBuf::from_absolute_path(config_parent)?,
            ));
            Ok(resolved)
        }
        Err(e) => {
            if e.kind() == io::ErrorKind::NotFound {
                migrate_config_toml(TomlValue::Table(toml::map::Map::new()), toml_file.as_path())
            } else {
                Err(io::Error::new(
                    e.kind(),
                    format!(
                        "Failed to read config file {}: {e}",
                        toml_file.as_path().display()
                    ),
                ))
            }
        }
    }?;

    let entry = create_entry(toml_value);
    Ok(match raw_source {
        Some((contents, base_dir)) => entry.with_raw_toml(contents, base_dir),
        None => entry,
    })
}

const LEGACY_FEATURE_ALIASES: &[(&str, &str)] = &[
    ("connectors", "apps"),
    ("experimental_use_unified_exec_tool", "unified_exec"),
    ("request_permissions", "exec_permission_approvals"),
    ("imagegenext", "image_generation"),
    ("collab", "multi_agent"),
    ("codex_hooks", "hooks"),
];

const LEGACY_WINDOWS_SANDBOX_FEATURE_KEYS: &[&str] = &[
    "experimental_windows_sandbox",
    "elevated_windows_sandbox",
    "enable_experimental_windows_sandbox",
];

const REMOVED_FEATURE_KEYS: &[&str] = &[
    "undo",
    "js_repl",
    "js_repl_tools_only",
    "terminal_resize_reflow",
    "search_tool",
    "codex_git_commit",
    "sqlite",
    "apply_patch_freeform",
    "request_rule",
    "remote_models",
    "multi_agent_mode",
    "apps_mcp_path_override",
    "tool_search",
    "tool_search_always_defer_mcp_tools",
    "unavailable_dummy_tools",
    "plugin_hooks",
    "external_migration",
    "resize_all_images",
    "skill_env_var_dependency_prompt",
    "mentions_v2",
    "steer",
    "collaboration_modes",
    "remote_control",
    "image_detail_original",
    "tui_app_server",
    "workspace_owner_usage_nudge",
    "responses_websockets",
    "responses_websockets_v2",
    "remote_compaction_v2",
    "chronicle",
    "telepathy",
    "token_budget",
    "context_management",
];

/// Apply the same semantic migration used when loading a config file.
pub fn migrate_config_toml(value: TomlValue, path: &Path) -> io::Result<TomlValue> {
    migrate_config_toml_for_source(value, &path.display().to_string())
}

// Preserve TOML value equality except that unchanged NaNs must not trigger a
// migration or replace a formatted item. Compare NaN bits to retain the sign.
fn migration_values_equal(left: &TomlValue, right: &TomlValue) -> bool {
    match (left, right) {
        (TomlValue::Float(left), TomlValue::Float(right)) if left.is_nan() && right.is_nan() => {
            left.to_bits() == right.to_bits()
        }
        (TomlValue::Array(left), TomlValue::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| migration_values_equal(left, right))
        }
        (TomlValue::Table(left), TomlValue::Table(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, left)| {
                    right
                        .get(key)
                        .is_some_and(|right| migration_values_equal(left, right))
                })
        }
        _ => left == right,
    }
}

/// Apply the loader's migrations before semantic edits, preserving unrelated
/// document formatting. Callers must hold the config writer lock.
pub fn migrate_config_document(
    document: &mut toml_edit::DocumentMut,
    path: &Path,
) -> io::Result<bool> {
    let original: TomlValue = toml::from_str(&document.to_string())
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    migrate_config_document_from_value(document, &original, path)
}

/// Apply migrations to a formatted document when its original value has
/// already been parsed from the same bytes under the config writer lock.
pub fn migrate_config_document_from_value(
    document: &mut toml_edit::DocumentMut,
    original: &TomlValue,
    path: &Path,
) -> io::Result<bool> {
    let migrated = migrate_config_toml(original.clone(), path)?;
    if migration_values_equal(original, &migrated) {
        return Ok(false);
    }
    let canonical = toml::to_string(&migrated)
        .map_err(io::Error::other)?
        .parse::<toml_edit::DocumentMut>()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let (Some(original_table), Some(migrated_table)) = (original.as_table(), migrated.as_table())
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "config root is not a table",
        ));
    };
    reconcile_migrated_table(
        document.as_table_mut(),
        original_table,
        migrated_table,
        canonical.as_table(),
    )?;
    Ok(true)
}

fn reconcile_migrated_table(
    document: &mut dyn toml_edit::TableLike,
    original: &toml::map::Map<String, TomlValue>,
    migrated: &toml::map::Map<String, TomlValue>,
    canonical: &dyn toml_edit::TableLike,
) -> io::Result<()> {
    for key in original.keys().filter(|key| !migrated.contains_key(*key)) {
        document.remove(key);
    }
    for (key, value) in migrated {
        let before = original.get(key);
        if before.is_some_and(|before| migration_values_equal(before, value)) {
            continue;
        }
        let replacement = canonical.get(key).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("migrated config entry `{key}` was not serialized"),
            )
        })?;
        if let (Some(TomlValue::Table(before)), TomlValue::Table(after)) = (before, value)
            && let Some(table) = document.get_mut(key).and_then(toml_edit::Item::as_table_like_mut)
            && let Some(canonical_table) = replacement.as_table_like()
        {
            reconcile_migrated_table(table, before, after, canonical_table)?;
        } else {
            document.insert(key, replacement.clone());
        }
    }
    Ok(())
}

pub(crate) fn migrate_config_toml_for_source(
    mut value: TomlValue,
    source: &str,
) -> io::Result<TomlValue> {
    let table = value.as_table_mut().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("config source {source} must contain a TOML table"),
        )
    })?;
    let version = match table.get("config_version") {
        None => 0,
        Some(TomlValue::Integer(version)) => *version,
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("config_version in {source} must be an integer"),
            ));
        }
    };
    if version == i64::from(crate::config_toml::CURRENT_CONFIG_VERSION) {
        remove_obsolete_config_entries(table);
        return Ok(value);
    }
    if version != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "unsupported config_version {version} in {source}; this build supports version {}",
                crate::config_toml::CURRENT_CONFIG_VERSION
            ),
        ));
    }

    migrate_legacy_config_table(table);
    table.insert(
        "config_version".to_string(),
        TomlValue::Integer(i64::from(crate::config_toml::CURRENT_CONFIG_VERSION)),
    );
    Ok(value)
}

fn migrate_legacy_config_table(table: &mut toml::map::Map<String, TomlValue>) {
    if let Some(alias_value) = table.remove("experimental_use_unified_exec_tool") {
        let features = table
            .entry("features".to_string())
            .or_insert_with(|| TomlValue::Table(toml::map::Map::new()));
        if let Some(features) = features.as_table_mut() {
            features
                .entry("unified_exec".to_string())
                .or_insert(alias_value);
        }
    }

    remove_obsolete_config_entries(table);
    migrate_legacy_windows_sandbox_mode(table);
    if let Some(features) = table.get_mut("features").and_then(TomlValue::as_table_mut) {
        migrate_legacy_feature_table(features);
    }
    if let Some(profiles) = table.get_mut("profiles").and_then(TomlValue::as_table_mut) {
        for profile in profiles
            .iter_mut()
            .filter_map(|(_, value)| TomlValue::as_table_mut(value))
        {
            migrate_legacy_config_table(profile);
            profile.remove("config_version");
        }
    }
}

fn remove_obsolete_config_entries(table: &mut toml::map::Map<String, TomlValue>) {
    for ignored in [
        "model_supports_reasoning_summaries",
        "ghost_snapshot",
        "js_repl_node_path",
        "js_repl_node_module_dirs",
    ] {
        table.remove(ignored);
    }
    if let Some(notice) = table.get_mut("notice").and_then(TomlValue::as_table_mut) {
        notice.remove("hide_full_access_warning");
        notice.remove("external_config_migration_prompts");
    }
    if let Some(features) = table.get_mut("features").and_then(TomlValue::as_table_mut) {
        for key in REMOVED_FEATURE_KEYS {
            features.remove(*key);
        }
    }
    if let Some(profiles) = table.get_mut("profiles").and_then(TomlValue::as_table_mut) {
        for profile in profiles
            .iter_mut()
            .filter_map(|(_, value)| TomlValue::as_table_mut(value))
        {
            remove_obsolete_config_entries(profile);
        }
    }
}

fn migrate_legacy_windows_sandbox_mode(table: &mut toml::map::Map<String, TomlValue>) {
    let legacy_mode = table
        .get("features")
        .and_then(TomlValue::as_table)
        .and_then(|features| {
            if features
                .get("elevated_windows_sandbox")
                .and_then(TomlValue::as_bool)
                == Some(true)
            {
                Some("elevated")
            } else if [
                "experimental_windows_sandbox",
                "enable_experimental_windows_sandbox",
            ]
            .iter()
            .any(|key| features.get(*key).and_then(TomlValue::as_bool) == Some(true))
            {
                Some("unelevated")
            } else {
                None
            }
        });

    let Some(legacy_mode) = legacy_mode else {
        return;
    };
    let windows = table
        .entry("windows".to_string())
        .or_insert_with(|| TomlValue::Table(toml::map::Map::new()));
    if let Some(windows) = windows.as_table_mut() {
        windows
            .entry("sandbox".to_string())
            .or_insert_with(|| TomlValue::String(legacy_mode.to_string()));
    }
}

fn migrate_legacy_feature_table(features: &mut toml::map::Map<String, TomlValue>) {
    for (legacy, canonical) in LEGACY_FEATURE_ALIASES {
        if legacy == canonical {
            continue;
        }
        if let Some(value) = features.remove(*legacy) {
            features.entry((*canonical).to_string()).or_insert(value);
        }
    }
    for key in REMOVED_FEATURE_KEYS {
        features.remove(*key);
    }
    for key in LEGACY_WINDOWS_SANDBOX_FEATURE_KEYS {
        features.remove(*key);
    }
    if let Some(multi_agent_v2) = features
        .get_mut("multi_agent_v2")
        .and_then(TomlValue::as_table_mut)
    {
        multi_agent_v2.remove("usage_hint_enabled");
    }
}

fn validate_config_toml_strictly(
    toml_file: &Path,
    contents: &str,
    value: &TomlValue,
    base_dir: &Path,
) -> io::Result<()> {
    let _guard = AbsolutePathBufGuard::new(base_dir);
    if let Some(config_error) = config_error_from_ignored_config_layer_toml_value_fields(
        toml_file,
        contents,
        value.clone(),
    ) {
        Err(io_error_from_config_error(
            io::ErrorKind::InvalidData,
            config_error,
            /*source*/ None,
        ))
    } else {
        Ok(())
    }
}

fn cli_overrides_need_merged_validation(
    cli_overrides_layer: &TomlValue,
    base_dir: &Path,
) -> io::Result<bool> {
    let _guard = AbsolutePathBufGuard::new(base_dir);
    let ignored = ignored_config_toml_value_field(cli_overrides_layer.clone(), |_| true);
    let needs_merged_validation = ignored.is_err();
    if let Some(path) = ignored
        .ok()
        .flatten()
        .or_else(|| unknown_feature_toml_value_field(cli_overrides_layer))
    {
        return Err(unknown_cli_override_field(&path));
    }

    // A higher-priority layer may repair a known bad value. In that case,
    // retry unknown-field detection on the merged config, not the broken input.
    Ok(needs_merged_validation)
}

fn validate_surviving_cli_overrides(stack: &ConfigLayerStack) -> io::Result<()> {
    let layers = stack.layers_high_to_low();
    // Thread layers of equal precedence are inserted after the CLI, so the
    // original CLI layer is the lowest-precedence SessionFlags entry.
    let Some(cli_index) = layers
        .iter()
        .rposition(|layer| matches!(layer.name, ConfigLayerSource::SessionFlags))
    else {
        return Ok(());
    };
    let cli = &layers[cli_index].config;
    let survives_cli = |path: &[String]| {
        let cli_value = path.iter().try_fold(cli, |value, segment| match value {
            TomlValue::Array(items) => segment.parse::<usize>().ok().and_then(|i| items.get(i)),
            _ => value.get(segment.as_str()),
        });
        cli_value.is_some_and(|cli_value| {
            !layers[..cli_index]
                .iter()
                .any(|layer| overlay_replaces_cli_path(&layer.config, path, cli_value))
        })
    };
    if let Ok(Some(path)) = ignored_config_toml_value_field(stack.effective_config(), survives_cli) {
        return Err(unknown_cli_override_field(&path));
    }
    // Keep the existing typed diagnostic if the merged value still fails.
    Ok(())
}

fn overlay_replaces_cli_path(
    mut overlay: &TomlValue,
    path: &[String],
    cli_value: &TomlValue,
) -> bool {
    for (index, segment) in path.iter().enumerate() {
        if let Some(table) = overlay.as_table() {
            let Some(next) = table.get(segment) else {
                return false;
            };
            overlay = next;
        } else if overlay.is_bool() && is_multi_agent_v2_feature_path(&path[..index]) {
            // An upper boolean toggle merges as .enabled into lower settings.
            return segment == "enabled";
        } else {
            // Non-table overlays replace their entire subtree.
            return true;
        }
    }
    // Two tables at the target key merge rather than replacing the CLI field.
    !(overlay.is_table() && cli_value.is_table())
}

fn unknown_cli_override_field(path: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("unknown configuration field `{path}` in -c/--config override"),
    )
}

/// If available, load requirements from the Windows system `requirements.toml`
/// location as a requirements layer.
pub async fn load_requirements_toml(
    fs: &dyn ExecutorFileSystem,
    requirements_toml_file: &AbsolutePathBuf,
) -> io::Result<Option<RequirementsLayerEntry>> {
    let requirements_toml_file_uri = PathUri::from_abs_path(requirements_toml_file);
    match fs
        .read_file_text(&requirements_toml_file_uri, /*sandbox*/ None)
        .await
    {
        Ok(contents) => {
            let requirements_parent = requirements_toml_file.parent().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Requirements file {} has no parent directory",
                        requirements_toml_file.as_ref().display()
                    ),
                )
            })?;
            let base_dir = AbsolutePathBuf::from_absolute_path(requirements_parent)?;
            Ok(Some(
                RequirementsLayerEntry::from_toml(
                    RequirementSource::SystemRequirementsToml {
                        file: requirements_toml_file.clone(),
                    },
                    contents,
                )
                .with_base_dir(base_dir),
            ))
        }
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                Err(io::Error::new(
                    e.kind(),
                    format!(
                        "Failed to read requirements file {}: {e}",
                        requirements_toml_file.as_path().display(),
                    ),
                ))
            } else {
                Ok(None)
            }
        }
    }
}

fn system_requirements_toml_file() -> io::Result<AbsolutePathBuf> {
    windows_system_requirements_toml_file()
}

fn system_requirements_toml_file_with_overrides(
    overrides: &LoaderOverrides,
) -> io::Result<AbsolutePathBuf> {
    match &overrides.system_requirements_path {
        Some(path) => AbsolutePathBuf::from_absolute_path(path),
        None => system_requirements_toml_file(),
    }
}

pub fn system_config_toml_file() -> io::Result<AbsolutePathBuf> {
    windows_system_config_toml_file()
}

fn system_config_toml_file_with_overrides(
    overrides: &LoaderOverrides,
) -> io::Result<AbsolutePathBuf> {
    match &overrides.system_config_path {
        Some(path) => AbsolutePathBuf::from_absolute_path(path),
        None => system_config_toml_file(),
    }
}

fn windows_codex_system_dir() -> PathBuf {
    let program_data = windows_program_data_dir_from_known_folder().unwrap_or_else(|err| {
        tracing::warn!(
            error = %err,
            "Failed to resolve ProgramData known folder; using default path"
        );
        PathBuf::from(DEFAULT_PROGRAM_DATA_DIR_WINDOWS)
    });
    program_data.join("OpenAI").join("Codex")
}

fn windows_system_requirements_toml_file() -> io::Result<AbsolutePathBuf> {
    let requirements_toml_file = windows_codex_system_dir().join("requirements.toml");
    AbsolutePathBuf::try_from(requirements_toml_file)
}

fn windows_system_config_toml_file() -> io::Result<AbsolutePathBuf> {
    let config_toml_file = windows_codex_system_dir().join("config.toml");
    AbsolutePathBuf::try_from(config_toml_file)
}

fn windows_program_data_dir_from_known_folder() -> io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::FOLDERID_ProgramData;
    use windows_sys::Win32::UI::Shell::KF_FLAG_DEFAULT;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;

    let mut path_ptr = std::ptr::null_mut::<u16>();
    let known_folder_flags = u32::try_from(KF_FLAG_DEFAULT).map_err(|_| {
        io::Error::other(format!(
            "KF_FLAG_DEFAULT did not fit in u32: {KF_FLAG_DEFAULT}"
        ))
    })?;
    // Known folder IDs reference:
    // https://learn.microsoft.com/en-us/windows/win32/shell/knownfolderid
    // SAFETY: SHGetKnownFolderPath initializes path_ptr with a CoTaskMem-allocated,
    // null-terminated UTF-16 string on success.
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_ProgramData,
            known_folder_flags,
            std::ptr::null_mut(),
            &mut path_ptr,
        )
    };
    if hr != 0 {
        // SAFETY: The API requires freeing its output even on failure;
        // CoTaskMemFree also accepts the initial null pointer.
        unsafe { CoTaskMemFree(path_ptr.cast()) };
        return Err(io::Error::other(format!(
            "SHGetKnownFolderPath(FOLDERID_ProgramData) failed with HRESULT {hr:#010x}"
        )));
    }
    if path_ptr.is_null() {
        return Err(io::Error::other(
            "SHGetKnownFolderPath(FOLDERID_ProgramData) returned a null pointer",
        ));
    }

    // SAFETY: path_ptr is a valid null-terminated UTF-16 string allocated by
    // SHGetKnownFolderPath and must be freed with CoTaskMemFree.
    let path = unsafe {
        let mut len = 0usize;
        while *path_ptr.add(len) != 0 {
            len += 1;
        }
        let wide = std::slice::from_raw_parts(path_ptr, len);
        let path = PathBuf::from(OsString::from_wide(wide));
        CoTaskMemFree(path_ptr.cast());
        path
    };

    Ok(path)
}

fn requirements_layers_from_legacy_scheme(
    loaded_config_layers: &LoadedConfigLayers,
) -> io::Result<Vec<RequirementsLayerEntry>> {
    let Some(config) = &loaded_config_layers.managed_config else {
        return Ok(Vec::new());
    };
    let fields = ["approval_policy", "sandbox_mode"].into_iter()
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
        sandbox_mode,
    } = legacy;
    let mut table = toml::map::Map::new();
    if let Some(approval_policy) = approval_policy {
        table.insert(
            "allowed_approval_policies".to_string(),
            toml_value_from_serializable(vec![approval_policy])?,
        );
    }
    if let Some(sandbox_mode) = sandbox_mode {
        let required_mode: SandboxModeRequirement = sandbox_mode.into();
        // Allowing read-only is a requirement for Codex to function correctly.
        // So in this backfill path, we append read-only if it's not already specified.
        let mut allowed_modes = vec![SandboxModeRequirement::ReadOnly];
        if required_mode != SandboxModeRequirement::ReadOnly {
            allowed_modes.push(required_mode);
        }
        table.insert(
            "allowed_sandbox_modes".to_string(),
            toml_value_from_serializable(allowed_modes)?,
        );
    }
    Ok(TomlValue::Table(table))
}

fn toml_value_from_serializable<T: serde::Serialize>(value: T) -> io::Result<TomlValue> {
    TomlValue::try_from(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

struct ProjectTrustContext {
    project_root: AbsolutePathBuf,
    /// Whether `project_root` came from a marker rather than falling back to `cwd`.
    has_project_root_marker: bool,
    project_root_key: String,
    project_root_lookup_keys: Vec<String>,
    checkout_root: Option<AbsolutePathBuf>,
    repo_root: Option<AbsolutePathBuf>,
    repo_root_key: Option<String>,
    repo_root_lookup_keys: Option<Vec<String>>,
    projects_trust: ProjectLookup<'static, TrustLevel>,
    user_config_file: AbsolutePathBuf,
}

struct ProjectTrustDecision {
    trust_level: Option<TrustLevel>,
    trust_key: String,
}

impl ProjectTrustDecision {
    fn is_trusted(&self) -> bool {
        matches!(self.trust_level, Some(TrustLevel::Trusted))
    }
}

impl ProjectTrustContext {
    fn decision_for_lookup_keys(
        &self,
        lookup_keys: impl IntoIterator<Item = String>,
    ) -> Option<ProjectTrustDecision> {
        lookup_keys.into_iter().find_map(|lookup_key| {
            self.projects_trust
                .get(&lookup_key)
                .map(|(trust_key, trust_level)| ProjectTrustDecision {
                    trust_level: Some(*trust_level),
                    trust_key: trust_key.to_string(),
                })
        })
    }

    fn active_project_lookup_keys_for_cwd(&self, cwd: &AbsolutePathBuf) -> Vec<String> {
        let mut lookup_keys = normalized_project_lookup_keys(cwd.as_path());
        if let Some(repo_root_lookup_keys) = self.repo_root_lookup_keys.as_ref() {
            for key in repo_root_lookup_keys {
                if !lookup_keys.contains(key) {
                    lookup_keys.push(key.clone());
                }
            }
        }
        lookup_keys
    }

    fn decision_for_dir(&self, dir: &AbsolutePathBuf) -> ProjectTrustDecision {
        if let Some(decision) =
            self.decision_for_lookup_keys(normalized_project_lookup_keys(dir.as_path()))
        {
            return decision;
        }

        if let Some(decision) = self.decision_for_lookup_keys(self.project_root_lookup_keys.clone())
        {
            return decision;
        }

        if let Some(repo_root_lookup_keys) = self.repo_root_lookup_keys.clone()
            && let Some(decision) = self.decision_for_lookup_keys(repo_root_lookup_keys)
        {
            return decision;
        }

        ProjectTrustDecision {
            trust_level: None,
            trust_key: self
                .repo_root_key
                .clone()
                .unwrap_or_else(|| self.project_root_key.clone()),
        }
    }

    fn disabled_reason_for_decision(&self, decision: &ProjectTrustDecision) -> Option<String> {
        if decision.is_trusted() {
            return None;
        }

        let gated_features = "project-local config, hooks, and exec policies";
        let trust_key = decision.trust_key.as_str();
        let user_config_file = self.user_config_file.as_path().display();
        match decision.trust_level {
            Some(TrustLevel::Untrusted) => Some(format!(
                "{trust_key} is marked as untrusted in {user_config_file}. To load {gated_features}, mark it trusted."
            )),
            _ => Some(format!(
                "To load {gated_features}, add {trust_key} as a trusted project in {user_config_file}."
            )),
        }
    }

    fn root_checkout_hooks_folder_for_dir(&self, dir: &AbsolutePathBuf) -> Option<AbsolutePathBuf> {
        let checkout_root = self.checkout_root.as_ref()?;
        let repo_root = self.repo_root.as_ref()?;
        // Regular checkouts resolve both paths to the same root; linked worktrees do not.
        if checkout_root == repo_root {
            return None;
        }

        let relative_dir = dir.as_path().strip_prefix(checkout_root.as_path()).ok()?;
        Some(repo_root.join(relative_dir).join(".codex"))
    }
}

fn project_layer_entry(
    dot_codex_folder: &AbsolutePathBuf,
    config: TomlValue,
    disabled_reason: Option<String>,
    hooks_config_folder_override: Option<AbsolutePathBuf>,
) -> ConfigLayerEntry {
    let source = ConfigLayerSource::Project {
        dot_codex_folder: dot_codex_folder.clone(),
    };

    let entry = if let Some(reason) = disabled_reason {
        ConfigLayerEntry::new_disabled(source, config, reason)
    } else {
        ConfigLayerEntry::new(source, config)
    };
    entry.with_hooks_config_folder_override(hooks_config_folder_override)
}

fn sanitize_project_config(config: &mut TomlValue) -> Vec<String> {
    let Some(table) = config.as_table_mut() else {
        return Vec::new();
    };

    let mut ignored_keys = Vec::new();
    for key in PROJECT_LOCAL_CONFIG_DENYLIST {
        if table.remove(*key).is_some() {
            ignored_keys.push((*key).to_string());
        }
    }
    if let Some(features) = table.get_mut("features").and_then(TomlValue::as_table_mut)
        && features.remove("respect_system_proxy").is_some()
    {
        ignored_keys.push("features.respect_system_proxy".to_string());
    }
    // Lock replay replaces ordinary layers with authoritative user contents.
    // Repository provenance must never select that replacement (or its output).
    if let Some(debug) = table.get_mut("debug").and_then(TomlValue::as_table_mut)
        && debug.remove("config_lockfile").is_some()
    {
        ignored_keys.push("debug.config_lockfile".to_string());
    }

    ignored_keys
}

fn project_ignored_config_keys_warning(
    dot_codex_folder: &AbsolutePathBuf,
    ignored_keys: &[String],
) -> String {
    let config_path = dot_codex_folder.join(CONFIG_TOML_FILE);
    let ignored_keys = ignored_keys.join(", ");
    format!(
        concat!(
            "Ignored unsupported project-local config keys in {config_path}: {ignored_keys}. ",
            "If you want these settings to apply, manually set them in your ",
            "user-level config.toml."
        ),
        config_path = config_path.display(),
        ignored_keys = ignored_keys,
    )
}

async fn project_trust_context(
    fs: &dyn ExecutorFileSystem,
    projects: std::collections::HashMap<String, ProjectConfig>,
    cwd: &AbsolutePathBuf,
    project_root_markers: &[String],
    user_config_file: &AbsolutePathBuf,
) -> io::Result<ProjectTrustContext> {
    let mut probes = std::collections::HashMap::new();
    let discovered_root = find_project_root(fs, cwd, project_root_markers, &mut probes).await?;
    let has_project_root_marker = discovered_root.is_some();
    let project_root = discovered_root.unwrap_or_else(|| cwd.clone());

    let project_root_lookup_keys = normalized_project_lookup_keys(project_root.as_path());
    let project_root_key = project_root_lookup_keys
        .first()
        .cloned()
        .unwrap_or_else(|| project_trust_key(project_root.as_path()));
    let checkout_root = find_git_checkout_root(fs, cwd, &mut probes).await?;
    let repo_root = match checkout_root.as_ref() {
        Some(root) => resolve_root_git_project_for_trust_from_checkout(fs, root).await,
        None => None,
    };
    let repo_root_lookup_keys = repo_root
        .as_ref()
        .map(|root| normalized_project_lookup_keys(root.as_path()));
    let repo_root_key = repo_root_lookup_keys
        .as_ref()
        .and_then(|keys| keys.first().cloned());

    let projects_trust = ProjectLookup::new(
        projects
            .into_iter()
            .filter_map(|(key, project)| project.trust_level.map(|trust_level| (key, trust_level)))
            .collect(),
    );

    Ok(ProjectTrustContext {
        project_root,
        has_project_root_marker,
        project_root_key,
        project_root_lookup_keys,
        checkout_root,
        repo_root,
        repo_root_key,
        repo_root_lookup_keys,
        projects_trust,
        user_config_file: user_config_file.clone(),
    })
}

/// Canonicalize the path and convert it to a string to be used as a key in the
/// projects trust map. On Windows, strips UNC, when possible, to try to ensure
/// that different paths that point to the same location have the same key.
pub fn project_trust_key(path: &Path) -> String {
    normalized_project_lookup_keys(path)
        .into_iter()
        .next()
        .unwrap_or_else(|| normalize_project_lookup_key(&path.to_string_lossy()))
}

/// Takes a `toml::Value` parsed from a config.toml file and walks through it,
/// resolving any `AbsolutePathBuf` fields against `base_dir`, returning a new
/// `toml::Value` with the same shape but with paths resolved.
///
/// This ensures that multiple config layers can be merged together correctly
/// even if they were loaded from different directories.
#[doc(hidden)]
pub fn resolve_relative_paths_in_config_toml(
    value_from_config_toml: TomlValue,
    base_dir: &Path,
) -> io::Result<TomlValue> {
    // Use the serialize/deserialize round-trip to convert the
    // `toml::Value` into a `ConfigToml` with `AbsolutePath
    let _guard = AbsolutePathBufGuard::new(base_dir);
    let Ok(resolved) = value_from_config_toml.clone().try_into::<ConfigToml>() else {
        // Lower-layer errors can be overridden later. Resolve independent
        // fields now so their surviving paths retain this layer's base directory.
        let mut partial = value_from_config_toml;
        if let Some(table) = partial.as_table_mut() {
            for (key, value) in table {
                let field =
                    TomlValue::Table(toml::map::Map::from_iter([(key.clone(), value.clone())]));
                if let Ok(resolved) = field.try_into::<ConfigToml>() {
                    let resolved = TomlValue::try_from(resolved).map_err(io::Error::other)?;
                    if let Some(resolved) = resolved.get(key) {
                        *value = copy_shape_from_original(value, resolved);
                    }
                }
            }
        }
        resolve_nested_path_fields(&mut partial)?;
        return Ok(partial);
    };
    drop(_guard);

    let resolved_value = TomlValue::try_from(resolved).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Failed to serialize resolved config: {e}"),
        )
    })?;

    Ok(copy_shape_from_original(
        &value_from_config_toml,
        &resolved_value,
    ))
}

// Recover schema-declared nested paths even when a sibling prevents the typed
// round trip. Keep invalid path values intact for the later validation boundary.
fn resolve_nested_path_fields(value: &mut TomlValue) -> io::Result<()> {
    fn path(value: &mut TomlValue) -> io::Result<()> {
        if let Ok(resolved) = value.clone().try_into::<AbsolutePathBuf>() {
            *value = TomlValue::try_from(resolved).map_err(io::Error::other)?;
        }
        Ok(())
    }
    if let Some(roots) = value
        .get_mut("sandbox_workspace_write")
        .and_then(|sandbox| sandbox.get_mut("writable_roots"))
        .and_then(TomlValue::as_array_mut)
    {
        for root in roots {
            path(root)?;
        }
    }
    if let Some(lock) = value
        .get_mut("debug")
        .and_then(|debug| debug.get_mut("config_lockfile"))
    {
        for key in ["export_dir", "load_path"] {
            if let Some(value) = lock.get_mut(key) {
                path(value)?;
            }
        }
    }
    if let Some(agents) = value.get_mut("agents").and_then(TomlValue::as_table_mut) {
        for (_, role) in agents.iter_mut() {
            if let Some(value) = role.get_mut("config_file") {
                path(value)?;
            }
        }
    }
    if let Some(providers) = value.get_mut("model_providers").and_then(TomlValue::as_table_mut) {
        for (_, provider) in providers.iter_mut() {
            if let Some(cwd) = provider.get_mut("auth").and_then(|auth| auth.get_mut("cwd")) {
                path(cwd)?;
            }
        }
    }
    if let Some(profiles) = value.get_mut("profiles").and_then(TomlValue::as_table_mut) {
        for (_, profile) in profiles.iter_mut() {
            for key in [
                "model_catalog_json",
                "model_instructions_file",
                "experimental_compact_prompt_file",
            ] {
                if let Some(value) = profile.get_mut(key) {
                    path(value)?;
                }
            }
        }
    }
    Ok(())
}

/// Ensure that every field in `original` is present in the returned
/// `toml::Value`, taking the value from `resolved` where possible. This ensures
/// the fields that we "removed" during the serialize/deserialize round-trip in
/// `resolve_config_paths` are preserved, out of an abundance of caution.
fn copy_shape_from_original(original: &TomlValue, resolved: &TomlValue) -> TomlValue {
    match (original, resolved) {
        (TomlValue::Table(original_table), TomlValue::Table(resolved_table)) => {
            let mut table = toml::map::Map::new();
            for (key, original_value) in original_table {
                let resolved_value = resolved_table.get(key).unwrap_or(original_value);
                table.insert(
                    key.clone(),
                    copy_shape_from_original(original_value, resolved_value),
                );
            }
            TomlValue::Table(table)
        }
        (TomlValue::Array(original_array), TomlValue::Array(resolved_array)) => {
            let mut items = Vec::new();
            for (index, original_value) in original_array.iter().enumerate() {
                let resolved_value = resolved_array.get(index).unwrap_or(original_value);
                items.push(copy_shape_from_original(original_value, resolved_value));
            }
            TomlValue::Array(items)
        }
        (_, resolved_value) => resolved_value.clone(),
    }
}

/// Finds the nearest ancestor holding a project root marker. `None` means no
/// marker was found; callers fall back to `cwd` but must keep the distinction.
async fn find_project_root(
    fs: &dyn ExecutorFileSystem,
    cwd: &AbsolutePathBuf,
    project_root_markers: &[String],
    probes: &mut DiscoveryProbes,
) -> io::Result<Option<AbsolutePathBuf>> {
    if project_root_markers.is_empty() {
        return Ok(None);
    }

    for ancestor in cwd.ancestors() {
        for marker in project_root_markers {
            let marker_path = ancestor.join(marker);
            if cached_discovery_metadata(fs, &marker_path, probes)
                .await?
                .is_some()
            {
                return Ok(Some(ancestor));
            }
        }
    }
    Ok(None)
}

async fn find_git_checkout_root(
    fs: &dyn ExecutorFileSystem,
    cwd: &AbsolutePathBuf,
    probes: &mut DiscoveryProbes,
) -> io::Result<Option<AbsolutePathBuf>> {
    let base = match cached_discovery_metadata(fs, cwd, probes).await? {
        Some(metadata) if metadata.is_directory => cwd.clone(),
        _ => match cwd.parent() {
            Some(parent) => parent,
            None => return Ok(None),
        },
    };

    for dir in base.ancestors() {
        if cached_discovery_metadata(fs, &dir.join(".git"), probes)
            .await?
            .is_some()
        {
            return Ok(Some(dir));
        }
    }
    Ok(None)
}

type DiscoveryProbes =
    std::collections::HashMap<AbsolutePathBuf, Option<codex_file_system::FileMetadata>>;

async fn cached_discovery_metadata(
    fs: &dyn ExecutorFileSystem,
    path: &AbsolutePathBuf,
    probes: &mut DiscoveryProbes,
) -> io::Result<Option<codex_file_system::FileMetadata>> {
    if let Some(metadata) = probes.get(path) {
        return Ok(metadata.clone());
    }
    let metadata = discovery_metadata(fs, path).await?;
    probes.insert(path.clone(), metadata.clone());
    Ok(metadata)
}

// Discovery needs only these top-level values; full layers are retained for the final config.
fn merge_project_discovery_layer(base: &mut TomlValue, layer: &TomlValue) {
    let discovery = match layer {
        TomlValue::Table(table) => TomlValue::Table(
            ["project_root_markers", "projects"]
                .into_iter()
                .filter_map(|key| table.get(key).map(|value| (key.to_owned(), value.clone())))
                .collect(),
        ),
        value => value.clone(),
    };
    crate::merge::merge_owned_toml_values(base, discovery);
}

async fn discovery_metadata(
    fs: &dyn ExecutorFileSystem,
    path: &AbsolutePathBuf,
) -> io::Result<Option<codex_file_system::FileMetadata>> {
    match fs.get_metadata(&PathUri::from_abs_path(path), None).await {
        Ok(metadata) => Ok(Some(metadata)),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(io::Error::new(
            err.kind(),
            format!("Failed to inspect {}: {err}", path.display()),
        )),
    }
}

struct LoadedProjectLayers {
    layers: Vec<ConfigLayerEntry>,
    startup_warnings: Vec<String>,
}

/// Return the appropriate list of layers (each with
/// [ConfigLayerSource::Project] as the source) between `cwd` and
/// `project_root`, inclusive. The list is ordered in _increasing_ precdence,
/// starting from folders closest to `project_root` (which is the lowest
/// precedence) to those closest to `cwd` (which is the highest precedence).
/// Any warnings are stack-level startup messages, not additional config layers.
async fn load_project_layers(
    fs: &dyn ExecutorFileSystem,
    cwd: &AbsolutePathBuf,
    project_root: &AbsolutePathBuf,
    trust_context: &ProjectTrustContext,
    codex_home: &Path,
    strict_config: bool,
) -> io::Result<LoadedProjectLayers> {
    let codex_home_abs = AbsolutePathBuf::from_absolute_path(codex_home)?;
    let codex_home_normalized = fs
        .canonicalize(&PathUri::from_abs_path(&codex_home_abs), None)
        .await
        .unwrap_or_else(|_| PathUri::from_abs_path(&codex_home_abs));
    let mut dirs = cwd
        .ancestors()
        .scan(false, |done, a| {
            if *done {
                None
            } else {
                if &a == project_root {
                    *done = true;
                }
                Some(a)
            }
        })
        .collect::<Vec<_>>();
    dirs.reverse();

    let mut layers = Vec::new();
    let mut startup_warnings = Vec::new();
    for dir in dirs {
        let decision = trust_context.decision_for_dir(&dir);
        let disabled_reason = trust_context.disabled_reason_for_decision(&decision);
        let dot_codex_abs = dir.join(".codex");
        let hooks_config_folder_override = trust_context.root_checkout_hooks_folder_for_dir(&dir);
        let dot_codex_uri = PathUri::from_abs_path(&dot_codex_abs);
        let (local_exists, local_missing) = match fs.get_metadata(&dot_codex_uri, None).await {
            Ok(metadata) => (metadata.is_directory, false),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (false, true),
            Err(err) if err.kind() == io::ErrorKind::NotADirectory => (false, false),
            // Keep a disabled placeholder for an inaccessible project, but
            // do not let irrelevant filesystem errors reject trusted layers.
            Err(_) if disabled_reason.is_some() => (true, false),
            Err(err) => {
                return Err(io::Error::new(
                    err.kind(),
                    format!("Failed to inspect {}: {err}", dot_codex_abs.display()),
                ));
            }
        };
        let hooks_exist = if !local_exists {
            if let Some(folder) = &hooks_config_folder_override {
                match discovery_metadata(fs, folder).await {
                    Ok(metadata) => metadata.is_some_and(|metadata| metadata.is_directory),
                    Err(_) if disabled_reason.is_some() => true,
                    Err(error) => return Err(error),
                }
            } else {
                false
            }
        } else {
            false
        };
        if !local_exists && !hooks_exist {
            continue;
        }

        // A missing worktree-local directory cannot alias CODEX_HOME or
        // contain config.toml. Keep probing present or non-directory paths
        // so symlink and read-error behavior is unchanged for those cases.
        let dot_codex_normalized = if local_missing {
            dot_codex_uri
        } else {
            fs.canonicalize(&dot_codex_uri, None)
                .await
                .unwrap_or(dot_codex_uri)
        };
        if dot_codex_abs == codex_home_abs || dot_codex_normalized == codex_home_normalized {
            continue;
        }
        if disabled_reason.is_some() {
            layers.push(project_layer_entry(
                &dot_codex_abs,
                TomlValue::Table(toml::map::Map::new()),
                disabled_reason,
                hooks_config_folder_override,
            ));
            continue;
        }
        let config_file = dot_codex_abs.join(CONFIG_TOML_FILE);
        let contents = if local_missing {
            None
        } else {
            let config_file_uri = PathUri::from_abs_path(&config_file);
            match fs.read_file_text(&config_file_uri, /*sandbox*/ None).await {
                Ok(contents) => Some(contents),
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) => {
                    let config_file_display = config_file.as_path().display();
                    return Err(io::Error::new(
                        err.kind(),
                        format!("Failed to read project config file {config_file_display}: {err}"),
                    ));
                }
            }
        };
        match contents {
            Some(contents) => {
                let config: TomlValue = match toml::from_str(&contents) {
                    Ok(config) => config,
                    Err(e) => {
                        if decision.is_trusted() {
                            let config_file_display = config_file.as_path().display();
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "Error parsing project config file {config_file_display}: {e}"
                                ),
                            ));
                        }
                        layers.push(project_layer_entry(
                            &dot_codex_abs,
                            TomlValue::Table(toml::map::Map::new()),
                            disabled_reason.clone(),
                            hooks_config_folder_override.clone(),
                        ));
                        continue;
                    }
                };
                let mut config = match migrate_config_toml(config, config_file.as_path()) {
                    Ok(config) => config,
                    Err(err) if decision.is_trusted() => return Err(err),
                    Err(_) => {
                        layers.push(project_layer_entry(
                            &dot_codex_abs,
                            TomlValue::Table(toml::map::Map::new()),
                            disabled_reason.clone(),
                            hooks_config_folder_override.clone(),
                        ));
                        continue;
                    }
                };
                let ignored_project_config_keys = sanitize_project_config(&mut config);
                // Linked worktrees never use their local hooks. The effective
                // root-checkout subtree is validated against its own source.
                if decision.is_trusted() && hooks_config_folder_override.is_some()
                    && let Some(table) = config.as_table_mut()
                {
                    table.remove("hooks");
                }
                if disabled_reason.is_none() && strict_config {
                    validate_config_toml_strictly(
                        config_file.as_path(),
                        &contents,
                        &config,
                        dot_codex_abs.as_path(),
                    )?;
                }
                let config =
                    resolve_relative_paths_in_config_toml(config, dot_codex_abs.as_path())?;
                let config = merge_root_checkout_project_hooks(
                    fs,
                    config,
                    hooks_config_folder_override.as_ref(),
                    decision.is_trusted(),
                    strict_config,
                )
                .await?;
                if disabled_reason.is_none() && !ignored_project_config_keys.is_empty() {
                    startup_warnings.push(project_ignored_config_keys_warning(
                        &dot_codex_abs,
                        &ignored_project_config_keys,
                    ));
                }
                let entry = project_layer_entry(
                    &dot_codex_abs,
                    config,
                    disabled_reason.clone(),
                    hooks_config_folder_override.clone(),
                );
                layers.push(entry.with_raw_toml(contents, dot_codex_abs.clone()));
            }
            None => {
                // With no config.toml, keep the project layer for inherited
                // hooks and any subfolders significant to the ConfigLayerStack.
                let config = merge_root_checkout_project_hooks(
                    fs,
                    TomlValue::Table(toml::map::Map::new()),
                    hooks_config_folder_override.as_ref(),
                    decision.is_trusted(),
                    strict_config,
                )
                .await?;
                layers.push(project_layer_entry(
                    &dot_codex_abs,
                    config,
                    disabled_reason,
                    hooks_config_folder_override,
                ));
            }
        }
    }

    Ok(LoadedProjectLayers {
        layers,
        startup_warnings,
    })
}

/// For linked worktrees, preserve ordinary worktree-local project config while
/// replacing only hook declarations with the matching root-checkout layer.
async fn merge_root_checkout_project_hooks(
    fs: &dyn ExecutorFileSystem,
    mut config: TomlValue,
    hooks_config_folder_override: Option<&AbsolutePathBuf>,
    is_trusted: bool,
    strict_config: bool,
) -> io::Result<TomlValue> {
    if !is_trusted {
        return Ok(config);
    }
    let Some(hooks_config_folder) = hooks_config_folder_override else {
        return Ok(config);
    };
    let hooks_config_file = hooks_config_folder.join(CONFIG_TOML_FILE);
    let hooks_config_file_uri = PathUri::from_abs_path(&hooks_config_file);
    let root_hooks = match fs
        .read_file_text(&hooks_config_file_uri, /*sandbox*/ None)
        .await
    {
        Ok(contents) => {
            let parsed = toml::from_str(&contents).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Error parsing project hooks config file {}: {err}",
                        hooks_config_file.as_path().display()
                    ),
                )
            })?;
            let mut parsed = migrate_config_toml(parsed, hooks_config_file.as_path())?;
            if let Some(hooks) = parsed.as_table_mut().and_then(|table| table.remove("hooks")) {
                // Only hooks are imported. Check the original value before path
                // resolution, and use the root-checkout file for diagnostics.
                let hooks = TomlValue::Table(toml::map::Map::from_iter([("hooks".into(), hooks)]));
                if strict_config {
                    validate_config_toml_strictly(
                        hooks_config_file.as_path(),
                        &contents,
                        &hooks,
                        hooks_config_folder.as_path(),
                    )?;
                }
                let mut resolved =
                    resolve_relative_paths_in_config_toml(hooks, hooks_config_folder.as_path())?;
                resolved.as_table_mut().and_then(|table| table.remove("hooks"))
            } else {
                None
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "Failed to read project hooks config file {}: {err}",
                    hooks_config_file.as_path().display()
                ),
            ));
        }
    };

    let Some(config_table) = config.as_table_mut() else {
        return Ok(config);
    };
    config_table.remove("hooks");
    if let Some(hooks) = root_hooks {
        config_table.insert("hooks".to_string(), hooks);
    }
    Ok(config)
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
    sandbox_mode: Option<SandboxMode>,
}


#[cfg(test)]
mod tests {
    #[test]
    fn project_discovery_merge_preserves_structural_precedence() {
        let mut entries = Vec::new();
        for source in [
            "project_root_markers=['first']\nprojects.one.trust_level='trusted'",
            "project_root_markers=['bad', 1]\nprojects.two.trust_level='untrusted'",
            "project_root_markers=false\nprojects=[]",
            "project_root_markers=['last']\nprojects.three.trust_level='trusted'",
        ] {
            entries.push(toml::from_str::<toml::Value>(source).unwrap());
        }
        let mut discovery = toml::Value::Table(toml::map::Map::new());
        let mut full = discovery.clone();
        for entry in &entries {
            super::merge_project_discovery_layer(&mut discovery, entry);
            crate::merge::merge_toml_values(&mut full, entry);
            for key in ["projects", "project_root_markers"] {
                assert_eq!(discovery.get(key), full.get(key));
            }
        }
    }
}
