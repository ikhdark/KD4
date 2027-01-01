//! Loading the configured plugins concurrently, each under its read lease.

use crate::is_openai_curated_marketplace_name;
use crate::manifest::load_plugin_manifest;
use crate::marketplace_policy::configured_plugins_from_stack;
use crate::store::PluginStore;
use crate::store::PluginStoreError;
use codex_config::ConfigLayerStack;
use codex_config::types::McpServerConfig;
use codex_config::types::PluginConfig;
use codex_plugin::LoadedPlugin;
use codex_plugin::PluginHookSource;
use codex_plugin::PluginId;
use std::collections::BTreeSet;
use std::collections::HashMap;
use tracing::instrument;
use tracing::warn;

mod apps;
mod cache_refresh;
mod capabilities;
mod curated_refresh;
mod hooks;
mod materialize;
mod mcp_servers;
pub use crate::loader::mcp_servers::DEFAULT_MCP_CONFIG_FILE;
mod remote_projection;
mod tree_comparison;

pub(crate) use crate::loader::curated_refresh::configured_curated_plugin_ids;
pub use crate::loader::curated_refresh::curated_plugin_cache_version;
pub(crate) use crate::loader::curated_refresh::refresh_curated_plugin_cache;
pub(crate) use cache_refresh::NonCuratedCacheRefreshOutcome;
pub(crate) use cache_refresh::refresh_non_curated_plugin_cache_from_marketplaces;
pub(crate) use cache_refresh::refresh_non_curated_plugin_cache_if_contents_changed_detailed;
pub(crate) use cache_refresh::source_needs_marketplace_lease_during_materialization;
pub(crate) use crate::loader::capabilities::unusable_parts;
pub(crate) use crate::loader::apps::discover_plugin_apps_from_manifest;
use crate::loader::hooks::discover_plugin_hooks;
pub(crate) use crate::loader::mcp_servers::discover_plugin_mcp_servers_from_manifest;
pub use crate::loader::hooks::load_plugin_hooks;
pub use crate::loader::apps::plugin_app_declarations_from_value;
pub use capabilities::plugin_capability_summary_from_root;
pub use materialize::MaterializedMarketplacePluginSource;
pub use materialize::materialize_marketplace_plugin_source;
pub(crate) use materialize::local_plugin_source_identity;
pub(crate) use materialize::materialized_path_unresolved;
pub(crate) use remote_projection::ProjectedPlugins;
pub(crate) use remote_projection::project_remote_installed_plugins;
pub(crate) use remote_projection::remote_installed_plugin_seed_to_config;
use remote_projection::merge_configured_plugins_with_remote_installed;
use remote_projection::remote_plugin_key;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const PLUGIN_NOT_INSTALLED: &str = "plugin is not installed";
// KD4 itself installs it again from the configured marketplace; see manager/maintenance.rs.
const DIFFERENT_MARKETPLACE_SOURCE: &str =
    "the installed plugin belongs to a different or unverified marketplace source";

/// Hook declarations and warnings projected from the active plugin load.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginHookLoadOutcome {
    pub hook_sources: Vec<PluginHookSource>,
    pub hook_load_warnings: Vec<String>,
}

pub(crate) struct LoadedPlugins {
    pub(crate) plugins: Vec<LoadedPlugin<McpServerConfig>>,
    pub(crate) remote_ids: HashMap<String, String>,
    pub(crate) remote_discovery_incomplete: bool,
    pub(crate) retryable_failure: bool,
    /// Enabled plugins that their marketplace could install or rebind again.
    pub(crate) missing: BTreeSet<String>,
}

/// One plugin with what its load says about a later attempt.
struct PluginLoad {
    plugin: LoadedPlugin<McpServerConfig>,
    retryable_failure: bool,
    missing: bool,
}

pub(crate) fn plugin_load_warnings(
    plugins: &[LoadedPlugin<McpServerConfig>],
) -> (Vec<String>, Vec<String>) {
    let mut capability_warnings = Vec::new();
    let mut discovery_warnings = Vec::new();
    for plugin in plugins.iter().filter(|plugin| plugin.enabled) {
        capability_warnings.extend(plugin.load_warnings.iter().map(|warning| {
            format!(
                "Plugin `{}`: {warning}. Other plugin capabilities were not disabled by this failure.",
                plugin.config_name
            )
        }));
        if let Some(error) = plugin.error.as_deref() {
            warn!(
                plugin = plugin.config_name,
                path = %plugin.root.display(),
                "failed to load plugin: {error}"
            );
            discovery_warnings.push(format!(
                "Failed to load plugin `{}`: {error}",
                plugin.config_name
            ));
        }
    }
    (capability_warnings, discovery_warnings)
}

/// Load configured plugins without applying auth-dependent runtime policies.
#[instrument(level = "trace", skip_all)]
pub(crate) async fn load_plugins_from_layer_stack(
    config_layer_stack: &ConfigLayerStack,
    extra_plugins: ProjectedPlugins,
    store: &PluginStore,
    remote_global_catalog_active: bool,
) -> Result<LoadedPlugins, String> {
    let ProjectedPlugins {
        configs, mut leases, remote_ids, account_plugins, retryable_failure: remote_discovery_incomplete,
    } = extra_plugins;
    let mut retryable_failure = remote_discovery_incomplete;
    let stack_for_config = config_layer_stack.clone();
    let store_for_config = store.clone();
    let (configured_plugins, marketplace_sources) = tokio::task::spawn_blocking(move || {
        let marketplace_config = stack_for_config.effective_config();
        let configured = configured_plugins_from_stack(&stack_for_config, store_for_config.codex_home().as_path());
        let configured_plugins = merge_configured_plugins_with_remote_installed(
            configured,
            configs,
            &account_plugins,
            marketplace_config.get("plugins").and_then(toml::Value::as_table),
            &store_for_config,
            remote_global_catalog_active,
        );
        let mut configured_plugins: Vec<_> = configured_plugins.into_iter().collect();
        configured_plugins.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));

        let configured_plugin_ids = configured_plugins
            .iter()
            .filter_map(|(configured_name, _)| PluginId::parse(configured_name).ok())
            .collect::<Vec<_>>();
        let mut marketplace_sources = HashMap::new();
        for id in &configured_plugin_ids {
            let marketplace_name = id.marketplace_name();
            if is_openai_curated_marketplace_name(marketplace_name) {
                continue;
            }
            if let Some(marketplace) = marketplace_config.get("marketplaces").and_then(|value| value.get(marketplace_name)) {
                marketplace_sources.entry(marketplace_name.to_owned()).or_insert_with(|| {
                    crate::installed_marketplaces::configured_marketplace_source_identity(marketplace_name, marketplace)
                });
            }
        }
        (configured_plugins, marketplace_sources)
    })
    .await
    .map_err(|err| format!("failed to resolve configured plugins: {err}"))?;

    const MAX_CONCURRENT_PLUGIN_LOADS: usize = 4;
    let plugin_count = configured_plugins.len();
    let mut configured = configured_plugins.into_iter().enumerate();
    let mut in_flight = tokio::task::JoinSet::new();
    let mut completed = Vec::with_capacity(plugin_count);
    let mut missing = BTreeSet::new();
    loop {
        while in_flight.len() < MAX_CONCURRENT_PLUGIN_LOADS {
            let Some((index, (configured_name, plugin))) = configured.next() else {
                break;
            };
            let expected_source = PluginId::parse(&configured_name)
                .ok()
                .filter(|_| !remote_ids.contains_key(&configured_name))
                .and_then(|id| marketplace_sources.get(id.marketplace_name()).cloned());
            let store = store.clone();
            let lease = leases.remove(&configured_name);
            in_flight.spawn(async move {
                let load = load_plugin(
                    configured_name, &plugin, &store, expected_source, lease,
                ).await;
                (index, load)
            });
        }
        let Some(result) = in_flight.join_next().await else {
            break;
        };
        let (index, load) =
            result.map_err(|err| format!("failed to load configured plugin: {err}"))?;
        if load.missing {
            missing.insert(load.plugin.config_name.clone());
        }
        completed.push((index, load.plugin));
        retryable_failure |= load.retryable_failure;
    }
    // Consumers keep the first active plugin for duplicates. Do not expose completion order.
    completed.sort_unstable_by_key(|(index, _)| *index);
    let plugins = completed
        .into_iter()
        .map(|(_, plugin)| plugin)
        .collect::<Vec<_>>();
    Ok(LoadedPlugins {
        plugins,
        remote_ids,
        remote_discovery_incomplete,
        retryable_failure,
        missing,
    })
}

async fn load_plugin(
    config_name: String,
    plugin: &PluginConfig,
    store: &PluginStore,
    expected_source: Option<Result<String, String>>,
    verified: Option<crate::store::PluginReadLease>,
) -> PluginLoad {
    let plugin_id = PluginId::parse(&config_name);
    let local_collision = verified.is_none() && remote_plugin_key(&config_name);
    let installation_retryable = plugin_id.is_ok();
    let mut uncommitted = false;
    let installation = if let Some(lease) = verified {
        Ok(lease)
    } else if let Ok(plugin_id) = &plugin_id {
        let plugin_id = plugin_id.clone();
        let store = store.clone();
        tokio::task::spawn_blocking(move || store.read_plugin(&plugin_id)).await
            .map_err(|err| format!("failed to resolve plugin root: {err}"))
            .and_then(|result| result.map_err(|err| {
                uncommitted = matches!(err, PluginStoreError::Uncommitted);
                err.to_string()
            }))
    } else {
        Err("invalid plugin id".to_string())
    };
    let root = installation
        .as_ref()
        .ok()
        .and_then(|installation| installation.root.clone())
        .unwrap_or_else(|| match &plugin_id {
            Ok(plugin_id) => store.plugin_base_root(plugin_id),
            Err(_) => store.root().clone(),
        });
    let mut loaded_plugin = LoadedPlugin {
        config_name,
        manifest_name: None,
        manifest_description: None,
        root,
        installation_id: installation.as_ref().ok().and_then(|installation| installation.installation_id.clone()),
        enabled: plugin.enabled,
        mcp_servers: HashMap::new(),
        apps: Vec::new(),
        hook_sources: Vec::new(),
        hook_load_warnings: Vec::new(),
        load_warnings: Vec::new(),
        error: None,
    };

    let finish = |plugin, retryable_failure| PluginLoad { plugin, retryable_failure, missing: false };
    let missing = |plugin, retryable_failure| PluginLoad { plugin, retryable_failure, missing: true };
    if !plugin.enabled {
        return finish(loaded_plugin, false);
    }

    // Keep this shared lease through manifest, MCP, app and hook parsing.
    // Publishers wait for it rather than replacing files midway through a read.
    let installation = match installation {
        Ok(installation) => installation,
        Err(err) => {
            loaded_plugin.error = Some(err);
            return if uncommitted {
                missing(loaded_plugin, installation_retryable)
            } else {
                finish(loaded_plugin, installation_retryable)
            };
        }
    };
    if local_collision {
        // A shared cache name is not an admission credential. Require local
        // provenance under this lease, never a remote or unidentified bundle.
        if !installation.has_local_source() || !matches!(installation.remote_plugin_id(), Ok(None)) {
            loaded_plugin.error = Some("no verified local plugin installation".to_string());
            return finish(loaded_plugin, false);
        }
    }
    if let Some(expected_source) = expected_source {
        match expected_source {
            Ok(expected) if installation.matches_marketplace_source(&expected) => {}
            Ok(_) => {
                loaded_plugin.error = Some(DIFFERENT_MARKETPLACE_SOURCE.to_string());
                return missing(loaded_plugin, false);
            }
            Err(err) => {
                loaded_plugin.error = Some(err);
                return finish(loaded_plugin, false);
            }
        }
    }
    let active_plugin_root = installation.root.clone();
    let (loaded_plugin_id, plugin_root) = match plugin_id {
        Ok(plugin_id) => {
            let Some(plugin_root) = active_plugin_root else {
                loaded_plugin.error = Some(PLUGIN_NOT_INSTALLED.to_string());
                return missing(loaded_plugin, false);
            };
            (plugin_id, plugin_root)
        }
        Err(err) => {
            loaded_plugin.error = Some(err.to_string());
            return finish(loaded_plugin, false);
        }
    };

    let root_for_manifest = plugin_root.clone();
    let manifest = tokio::task::spawn_blocking(move || {
        if !root_for_manifest.as_path().is_dir() {
            return Err(crate::manifest::PLUGIN_ROOT_MISSING.to_string());
        }
        let manifest = load_plugin_manifest(root_for_manifest.as_path())
            .ok_or_else(|| crate::manifest::PLUGIN_MANIFEST_UNUSABLE.to_string())?;
        Ok(manifest)
    })
    .await
    .unwrap_or_else(|err| Err(format!("{}: {err}", crate::manifest::PLUGIN_MANIFEST_READ_FAILED)));
    let manifest = match manifest {
        Ok(manifest) => manifest,
        Err(err) => {
            loaded_plugin.error = Some(err);
            return finish(loaded_plugin, true);
        }
    };

    let manifest_paths = &manifest.paths;
    let hooks = async {
        let plugin_root = plugin_root.clone();
        let plugin_id = loaded_plugin_id.clone();
        let plugin_data_root = store.plugin_data_root(&plugin_id);
        let manifest_paths = manifest_paths.clone();
        tokio::task::spawn_blocking(move || {
            discover_plugin_hooks(&plugin_root, &plugin_id, &plugin_data_root, &manifest_paths)
        })
        .await
    };
    loaded_plugin.manifest_name = Some(manifest.display_name().to_string());
    loaded_plugin.manifest_description = manifest.description.clone();
    let plugin_data_root = store.plugin_data_root(&loaded_plugin_id);
    let mcp = async {
        discover_plugin_mcp_servers_from_manifest(
            codex_mcp::PluginFolders {
                root: plugin_root.as_path(),
                data: Some(plugin_data_root.as_path()),
            },
            manifest_paths,
            Some(&plugin.mcp_servers),
        )
        .await
    };
    let (mcp_servers, apps, hooks) = tokio::join!(
        mcp,
        discover_plugin_apps_from_manifest(plugin_root.as_path(), manifest_paths),
        hooks,
    );
    loaded_plugin.mcp_servers = mcp_servers.mcp_servers;
    loaded_plugin.apps = apps.apps;
    let mut retryable_failure = mcp_servers.retryable_failure || apps.retryable_failure;
    loaded_plugin.load_warnings.extend(mcp_servers.warnings);
    loaded_plugin.load_warnings.extend(apps.warnings);
    match hooks {
        Ok(hooks) => {
            loaded_plugin.hook_sources = hooks.sources;
            loaded_plugin.hook_load_warnings = hooks.warnings;
            retryable_failure |= hooks.retryable_failure;
        }
        Err(err) => {
            // Hook discovery is independent of the successfully loaded app and MCP declarations.
            loaded_plugin.hook_load_warnings.push(format!(
                "Plugin `{}`: {}",
                loaded_plugin.config_name,
                plugin_hooks_unreadable(err)
            ));
            retryable_failure = true;
        }
    }
    finish(loaded_plugin, retryable_failure)
}

/// The task that loads the hooks of one plugin ended without a result.
pub(crate) fn plugin_hooks_unreadable(err: impl std::fmt::Display) -> String {
    format!("failed to read plugin hooks: {err}")
}
