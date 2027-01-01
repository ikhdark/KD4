//! Owns which remotely installed plugins take part in a load, including precedence over local ones.

use std::collections::HashMap;
use std::collections::HashSet;

use codex_config::types::PluginConfig;
use codex_plugin::PluginId;
use tracing::warn;

use crate::is_openai_curated_marketplace_name;
use crate::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use crate::remote::RemoteInstalledPlugin;
use crate::remote::RemoteInstalledPluginSeedEntry;
use crate::store::PluginStore;

pub(super) fn remote_plugin_key(key: &str) -> bool {
    PluginId::parse(key).is_ok_and(|id| crate::remote::is_remote_marketplace(id.marketplace_name()))
}

pub(super) fn merge_configured_plugins_with_remote_installed(
    mut configured_plugins: HashMap<String, PluginConfig>,
    extra_plugins: HashMap<String, PluginConfig>,
    account_plugins: &HashSet<String>,
    settings: Option<&toml::Table>,
    store: &PluginStore,
    remote_global_catalog_active: bool,
) -> HashMap<String, PluginConfig> {
    // Local settings can restrict an admitted remote installation, never admit one.
    let mut extra_plugins = extra_plugins;
    for (key, remote) in &mut extra_plugins {
        // Local source policy filters admission, not restrictions on verified bundles.
        if let Some(settings) = settings {
            let mut overlays = settings.iter().filter(|(name, _)| name.eq_ignore_ascii_case(key));
            if let Some((_, value)) = overlays.next() {
                match value.clone().try_into::<PluginConfig>() {
                    Ok(config) if overlays.next().is_none() => {
                        remote.enabled &= config.enabled;
                        remote.mcp_servers = config.mcp_servers;
                    }
                    _ => remote.enabled = false,
                }
            }
        }
    }
    configured_plugins.retain(|key, _| !extra_plugins.contains_key(key));
    if remote_global_catalog_active {
        // The account's version of a plugin replaces the local one of the same name.
        // A curated plugin that the account does not have keeps running.
        configured_plugins.retain(|plugin_key, _| match PluginId::parse(plugin_key) {
            Ok(plugin_id) if plugin_id.marketplace_name() == crate::OPENAI_CURATED_MARKETPLACE_NAME => {
                !account_plugins.contains(plugin_id.plugin_name())
                    && store.active_plugin_version(&plugin_id).is_some()
            }
            _ => true,
        });
        configured_plugins.extend(extra_plugins);
        return configured_plugins;
    }

    let mut local_curated_installed_plugin_keys = HashMap::<String, Vec<String>>::new();
    for plugin_key in configured_plugins.keys() {
        let Ok(plugin_id) = PluginId::parse(plugin_key) else {
            continue;
        };
        if !is_openai_curated_marketplace_name(plugin_id.marketplace_name())
            || store.active_plugin_version(&plugin_id).is_none()
        {
            continue;
        }
        local_curated_installed_plugin_keys
            .entry(plugin_id.plugin_name().to_string())
            .or_default()
            .push(plugin_key.clone());
    }

    for (plugin_key, plugin_config) in extra_plugins {
        let remote_curated_plugin_name = PluginId::parse(&plugin_key).ok()
            .filter(|id| id.marketplace_name() == REMOTE_GLOBAL_MARKETPLACE_NAME)
            .map(|id| id.plugin_name().to_owned());
        let local_curated_plugin_keys = remote_curated_plugin_name
            .as_ref()
            .and_then(|plugin_name| local_curated_installed_plugin_keys.get(plugin_name));

        if local_curated_plugin_keys.is_some() {
            continue;
        }

        configured_plugins.insert(plugin_key, plugin_config);
    }

    configured_plugins
}

/// A verified remote projection owns the exact committed publications it admitted.
/// Keep each lease until its corresponding capability load finishes.
#[derive(Default)]
pub(crate) struct ProjectedPlugins {
    pub(super) configs: HashMap<String, PluginConfig>,
    pub(super) leases: HashMap<String, crate::store::PluginReadLease>,
    pub(super) remote_ids: HashMap<String, String>,
    /// Names in the account's own catalog that either run from there or that the
    /// user or an administrator switched off there.
    pub(super) account_plugins: HashSet<String>,
    pub(crate) retryable_failure: bool,
}

pub(crate) fn project_remote_installed_plugins(
    plugins: &[RemoteInstalledPlugin],
    store: &PluginStore,
) -> ProjectedPlugins {
    remote_installed_plugin_seed_to_config(
        &crate::remote::remote_installed_plugins_seed_entries(plugins),
        store,
    )
}

/// Projects a persisted remote installed seed exactly as an observed set.
pub(crate) fn remote_installed_plugin_seed_to_config(
    plugins: &[RemoteInstalledPluginSeedEntry],
    store: &PluginStore,
) -> ProjectedPlugins {
    let mut projected = ProjectedPlugins::default();
    for entry in plugins {
        let Ok(id) = PluginId::new(entry.name.clone(), entry.marketplace_name.clone()) else {
            warn!(target: super::LOG_TARGET, plugin = %entry.name, remote_id = %entry.id, "ignoring invalid remote installed plugin name");
            continue;
        };
        if !crate::remote::is_remote_marketplace(id.marketplace_name()) {
            continue;
        }
        let key = id.as_key();
        let account_plugin = id.marketplace_name() == REMOTE_GLOBAL_MARKETPLACE_NAME;
        if account_plugin && !entry.enabled {
            projected.account_plugins.insert(id.plugin_name().to_owned());
        }
        let lease = match store.read_plugin(&id) {
            Ok(lease) => lease,
            Err(err) => {
                warn!(target: super::LOG_TARGET, plugin = %key, %err, "could not inspect remote plugin installation");
                projected.retryable_failure = true;
                continue;
            }
        };
        // A missing bundle can be installed by sync after this observation.
        // Never cache an incomplete projection indefinitely.
        if !matches!(lease.remote_plugin_id(), Ok(Some(remote_id)) if remote_id == entry.id) {
            projected.retryable_failure = true;
            continue;
        }
        if account_plugin {
            projected.account_plugins.insert(id.plugin_name().to_owned());
        }
        projected.leases.insert(key.clone(), lease);
        projected.remote_ids.insert(key.clone(), entry.id.clone());
        projected.configs.insert(key, PluginConfig {
            enabled: entry.enabled,
            mcp_servers: HashMap::new(),
        });
    }
    projected
}
