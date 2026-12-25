//! Owns which configured plugins remain after managed marketplace policy.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;

use codex_config::ConfigLayerStack;
use codex_config::types::PluginConfig;
use codex_plugin::PluginId;

use crate::is_openai_curated_marketplace_name;
use super::MarketplacePolicy;
use super::managed_marketplace_config_name;

pub(crate) fn project_effective_user_config(
    config_layer_stack: &ConfigLayerStack,
    codex_home: &Path,
) -> toml::Value {
    let mut user_config = config_layer_stack.effective_config();
    let policy = MarketplacePolicy::from_requirements(config_layer_stack.requirements());
    if !policy.is_restricted() {
        return user_config;
    }
    let allowed_marketplace_names =
        allowed_configured_marketplace_names_with_policy(&user_config, &policy, codex_home);
    let configured_marketplace_names = user_config
        .get("marketplaces")
        .and_then(toml::Value::as_table)
        .map(|marketplaces| marketplaces.keys().cloned().collect::<HashSet<_>>())
        .unwrap_or_default();

    if let Some(marketplaces) = user_config
        .get_mut("marketplaces")
        .and_then(toml::Value::as_table_mut)
    {
        marketplaces
            .retain(|marketplace_name, _| allowed_marketplace_names.contains(marketplace_name));
    }
    if let Some(plugins) = user_config
        .get_mut("plugins")
        .and_then(toml::Value::as_table_mut)
    {
        plugins.retain(|plugin_key, _| {
            let Ok(plugin_id) = PluginId::parse(plugin_key) else {
                return false;
            };
            (is_openai_curated_marketplace_name(plugin_id.marketplace_name())
                && !configured_marketplace_names.contains(plugin_id.marketplace_name()))
                || allowed_marketplace_names.contains(plugin_id.marketplace_name())
        });
    }
    user_config
}

pub fn allowed_configured_marketplace_names(
    config_layer_stack: &ConfigLayerStack,
    codex_home: &Path,
) -> HashSet<String> {
    let user_config = config_layer_stack.effective_config();
    let policy = MarketplacePolicy::from_requirements(config_layer_stack.requirements());
    allowed_configured_marketplace_names_with_policy(&user_config, &policy, codex_home)
}

fn allowed_configured_marketplace_names_with_policy(
    user_config: &toml::Value,
    policy: &MarketplacePolicy,
    codex_home: &Path,
) -> HashSet<String> {
    let Some(marketplaces) = user_config
        .get("marketplaces")
        .and_then(toml::Value::as_table)
    else {
        return HashSet::new();
    };
    if !policy.is_restricted() {
        return marketplaces.keys().cloned().collect();
    }
    marketplaces
        .iter()
        .filter_map(|(marketplace_name, marketplace)| {
            let allowed = match managed_marketplace_config_name(codex_home, marketplace) {
                Some(expected_name) => expected_name == marketplace_name,
                None => policy
                    .validate_configured_marketplace(marketplace_name, marketplace)
                    .is_ok(),
            };
            allowed.then(|| marketplace_name.clone())
        })
        .collect()
}

pub(crate) fn configured_plugins_from_stack(
    config_layer_stack: &ConfigLayerStack,
    codex_home: &Path,
) -> HashMap<String, PluginConfig> {
    let user_config = project_effective_user_config(config_layer_stack, codex_home);
    decode_configured_plugins(&user_config).unwrap_or_else(|err| {
        tracing::warn!(target: super::LOG_TARGET, "invalid plugins config: {err}");
        HashMap::new()
    })
}

pub(crate) fn decode_configured_plugins(
    user_config: &toml::Value,
) -> Result<HashMap<String, PluginConfig>, toml::de::Error> {
    match user_config.get("plugins") {
        Some(plugins) => plugins.clone().try_into(),
        None => Ok(HashMap::new()),
    }
}
