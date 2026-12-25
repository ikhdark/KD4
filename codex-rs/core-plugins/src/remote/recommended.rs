//! Owns fetching and filtering the plugins the service recommends.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::time::Duration;

use codex_app_server_protocol_types::PluginInstallPolicy;
use codex_login::CodexAuth;
use codex_plugin::PluginId;
use serde::Deserialize;
use tracing::instrument;

use crate::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use crate::remote::RecommendedPlugin;
use crate::remote::RecommendedPluginsMode;
use crate::remote::RemotePluginCatalogError;
use crate::remote::RemotePluginServiceConfig;
use crate::remote::RemotePluginStatus;
use crate::remote::is_valid_remote_plugin_id;
use crate::remote::non_empty_string;
use crate::remote::transport::authenticated_request;
use crate::remote::transport::ensure_chatgpt_auth;
use crate::remote::transport::remote_plugin_service_url;
use crate::remote::transport::send_and_decode;

const RECOMMENDED_PLUGINS_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_RECOMMENDED_PLUGINS: usize = 50;

const MAX_RECOMMENDED_PLUGIN_NAME_LEN: usize = 64;

const MAX_RECOMMENDED_PLUGIN_DISPLAY_NAME_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RecommendedPluginsResponse {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    plugins: Vec<RecommendedPluginItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RecommendedPluginItem {
    id: String,
    name: String,
    #[serde(default)]
    status: Option<RemotePluginStatus>,
    #[serde(default)]
    installation_policy: Option<PluginInstallPolicy>,
    release: RecommendedPluginRelease,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RecommendedPluginRelease {
    display_name: String,
    #[serde(default)]
    app_ids: Vec<String>,
}

#[instrument(target = "codex_core_plugins::remote", level = "trace", skip_all)]
pub async fn fetch_recommended_plugins(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
) -> Result<RecommendedPluginsMode, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let url = remote_plugin_service_url(config, &["ps", "plugins", "suggested"])?;
    let client = &config.http_clients;
    let request = authenticated_request(client.get(&url), auth)
        .timeout(RECOMMENDED_PLUGINS_TIMEOUT)
        .query(&[("scope", "GLOBAL")]);
    let response: RecommendedPluginsResponse = send_and_decode(request, &url).await?;
    Ok(recommended_plugins_mode(response))
}

fn recommended_plugins_mode(response: RecommendedPluginsResponse) -> RecommendedPluginsMode {
    if response.enabled != Some(true) {
        return RecommendedPluginsMode::Legacy;
    }

    let mut plugins = BTreeMap::new();
    for plugin in response.plugins {
        if !is_valid_remote_plugin_id(&plugin.id)
            || plugin.name.chars().count() > MAX_RECOMMENDED_PLUGIN_NAME_LEN
            || plugin
                .status
                .is_some_and(|status| status != RemotePluginStatus::Enabled)
            || plugin
                .installation_policy
                .is_some_and(|policy| policy != PluginInstallPolicy::Available)
        {
            continue;
        }
        let plugin_id = match PluginId::new(
            plugin.name.clone(),
            REMOTE_GLOBAL_MARKETPLACE_NAME.to_string(),
        ) {
            Ok(plugin_id) => plugin_id,
            Err(err) => {
                tracing::warn!(
                    target: "codex_core_plugins::remote",
                    plugin_name = plugin.name,
                    error = %err,
                    "ignoring invalid recommended plugin"
                );
                continue;
            }
        };
        let RecommendedPluginRelease {
            display_name,
            app_ids,
        } = plugin.release;
        let display_name = non_empty_string(Some(&display_name))
            .unwrap_or_else(|| plugin.name.clone())
            .chars()
            .take(MAX_RECOMMENDED_PLUGIN_DISPLAY_NAME_LEN)
            .collect();
        let mut seen_app_ids = HashSet::new();
        let app_connector_ids = app_ids
            .into_iter()
            .filter(|app_id| !app_id.is_empty() && seen_app_ids.insert(app_id.clone()))
            .collect();
        let config_id = plugin_id.as_key();
        plugins
            .entry(config_id.clone())
            .or_insert(RecommendedPlugin {
                config_id,
                remote_plugin_id: plugin.id,
                display_name,
                app_connector_ids,
            });
    }

    RecommendedPluginsMode::Endpoint {
        plugins: plugins
            .into_values()
            .take(MAX_RECOMMENDED_PLUGINS)
            .collect(),
    }
}
