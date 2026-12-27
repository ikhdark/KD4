//! Owns legacy plugin suggestion eligibility and ordered metadata resolution.

mod remote_candidates;

use anyhow::Context;
use codex_login::CodexAuth;
use codex_plugin::PluginId;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tracing::warn;

use crate::ConfiguredMarketplaceListOutcome;
use crate::OPENAI_API_CURATED_MARKETPLACE_NAME;
use crate::OPENAI_BUNDLED_MARKETPLACE_NAME;
use crate::OPENAI_CURATED_MARKETPLACE_NAME;
use crate::PluginsConfigInput;
use crate::PluginsManager;
use crate::marketplace::MarketplacePluginInstallPolicy;
use crate::marketplace::marketplace_root_dir;
use crate::marketplace_policy::managed_marketplace_name;
use crate::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;

const TOOL_SUGGEST_DISCOVERABLE_PLUGIN_ALLOWLIST: &[&str] = &[
    "github@openai-curated",
    "notion@openai-curated",
    "slack@openai-curated",
    "gmail@openai-curated",
    "google-calendar@openai-curated",
    "google-drive@openai-curated",
    "openai-developers@openai-curated",
    "canva@openai-curated",
    "teams@openai-curated",
    "sharepoint@openai-curated",
    "outlook-email@openai-curated",
    "outlook-calendar@openai-curated",
    "linear@openai-curated",
    "figma@openai-curated",
    "github@openai-curated-remote",
    "notion@openai-curated-remote",
    "slack@openai-curated-remote",
    "gmail@openai-curated-remote",
    "google-calendar@openai-curated-remote",
    "google-drive@openai-curated-remote",
    "openai-developers@openai-curated-remote",
    "canva@openai-curated-remote",
    "teams@openai-curated-remote",
    "sharepoint@openai-curated-remote",
    "outlook-email@openai-curated-remote",
    "outlook-calendar@openai-curated-remote",
    "linear@openai-curated-remote",
    "figma@openai-curated-remote",
    "chrome@openai-bundled",
    "computer-use@openai-bundled",
];

#[derive(Debug, Clone)]
pub struct ToolSuggestPluginDiscoveryInput {
    pub plugins: PluginsConfigInput,
    pub configured_plugin_ids: HashSet<String>,
    pub disabled_plugin_ids: HashSet<String>,
    pub loaded_plugin_app_connector_ids: HashSet<String>,
}

impl ToolSuggestPluginDiscoveryInput {
    /// Filter on the blocking catalog worker, before scheduling any detail reads.
    pub(crate) fn retain_local_candidates(
        &self,
        codex_home: &Path,
        config: &toml::Value,
        outcome: &mut ConfiguredMarketplaceListOutcome,
    ) {
        // The normalized IDs alone cannot distinguish an absent list from
        // an explicit empty list (or a list containing only connectors).
        let automatic = self.configured_plugin_ids.is_empty()
            && config.get("tool_suggest").and_then(|table| table.get("discoverables")).is_none();
        let settings = config.get("plugins").and_then(toml::Value::as_table);
        for marketplace in &mut outcome.marketplaces {
            // A home manifest can claim any name. Require an admitted configured
            // source or the actual managed location, not just a matching label.
            let managed = automatic && marketplace_root_dir(&marketplace.path).is_ok_and(|root| {
                managed_marketplace_name(codex_home, &marketplace.path, &root)
                    == Some(marketplace.name.as_str())
            });
            let configured = config
                .get("marketplaces")
                .and_then(|entries| entries.get(&marketplace.name))
                .is_some();
            let automatic = automatic
                && (managed || configured)
                && !crate::remote::is_remote_marketplace(&marketplace.name);
            let bundled = managed && marketplace.name == OPENAI_BUNDLED_MARKETPLACE_NAME;
            marketplace.plugins.retain(|plugin| {
                if plugin.installed
                    || plugin.policy.installation == MarketplacePluginInstallPolicy::NotAvailable
                    || self.disabled_plugin_ids.contains(&plugin.id)
                {
                    return false;
                }
                // The stable host bundle is already selected by the client.
                // Elsewhere require an enabled plugin missing its installation:
                // indexing a marketplace alone must not nominate its contents.
                if self.configured_plugin_ids.contains(&plugin.id)
                    || is_tool_suggest_fallback_plugin(&plugin.id)
                {
                    return true;
                }
                let selected_bundle = bundled
                    && !settings.is_some_and(|entries| entries.contains_key(&plugin.id));
                automatic && (plugin.enabled || selected_bundle)
            });
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolSuggestDiscoverablePlugin {
    pub id: String,
    pub remote_plugin_id: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub mcp_server_names: Vec<String>,
    pub app_connector_ids: Vec<String>,
}

impl PluginsManager {
    pub async fn list_tool_suggest_discoverable_plugins(
        self: &Arc<Self>,
        input: &ToolSuggestPluginDiscoveryInput,
        auth: Option<&CodexAuth>,
    ) -> anyhow::Result<Vec<ToolSuggestDiscoverablePlugin>> {
        if !self.workspace_plugins_enabled().await {
            return Ok(Vec::new());
        }
        let use_remote_global_catalog = auth.is_some();
        let (outcome, curated_snapshot) = self
            .list_tool_suggest_marketplaces(
                input,
                /*include_openai_curated*/ !use_remote_global_catalog,
            )
            .await
            .context("failed to list plugin marketplaces for tool suggestions")?;

        let mut curated = Vec::new();
        let mut other = Vec::new();
        for marketplace in outcome.marketplaces {
            for plugin in marketplace.plugins {
                let candidates = if curated_snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.contains_plugin(&plugin.id))
                {
                    &mut curated
                } else {
                    &mut other
                };
                candidates.push((marketplace.name.clone(), plugin));
            }
        }

        // Release the publication lease before touching non-curated metadata or
        // the installed/remote plugin loaders, which can wait on other owners.
        let mut discoverable_plugins = Vec::new();
        for (candidates, snapshot) in [(curated, curated_snapshot), (other, None)] {
            let next_candidate = AtomicUsize::new(0);
            let resolve = || async {
                let mut resolved = Vec::new();
                loop {
                    let index = next_candidate.fetch_add(1, Ordering::Relaxed);
                    let Some((marketplace_name, plugin)) = candidates.get(index) else {
                        break;
                    };
                    let metadata = self
                        .tool_suggest_metadata_for_marketplace_plugin(
                            marketplace_name,
                            plugin,
                            snapshot.as_ref(),
                        )
                        .await;
                    resolved.push((index, metadata));
                }
                resolved
            };
            // Work-conserving bounded fan-out without spawning tasks or adding a stream dependency.
            let (first, second, third, fourth) =
                tokio::join!(resolve(), resolve(), resolve(), resolve());
            let mut resolved = first;
            resolved.extend(second);
            resolved.extend(third);
            resolved.extend(fourth);
            // Keep the previous candidate order for sort ties and diagnostics.
            resolved.sort_unstable_by_key(|(index, _)| *index);
            for (index, metadata) in resolved {
                match metadata {
                    Ok(plugin) => {
                        discoverable_plugins.push(ToolSuggestDiscoverablePlugin {
                            id: plugin.config_name,
                            remote_plugin_id: None,
                            name: plugin.display_name,
                            description: plugin.description,
                            mcp_server_names: plugin.mcp_server_names,
                            app_connector_ids: plugin
                                .app_connector_ids
                                .into_iter()
                                .map(|connector_id| connector_id.0)
                                .collect(),
                        });
                    }
                    Err(err) => {
                        warn!(
                            "failed to load discoverable plugin suggestion {}: {err:#}",
                            candidates[index].1.id
                        );
                    }
                }
            }
        }
        if use_remote_global_catalog
            && let Some(remote_installed_marketplaces) = self
                .remote_installed_plugin_marketplaces_for_suggestions(
                    &input.plugins, auth, &[REMOTE_GLOBAL_MARKETPLACE_NAME],
                )
                .await
        {
            self.remote_candidates(
                input,
                auth,
                &mut discoverable_plugins,
                remote_installed_marketplaces,
            )
            .await;
        }
        discoverable_plugins.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(discoverable_plugins)
    }

}

fn is_tool_suggest_fallback_plugin(plugin_id: &str) -> bool {
    if TOOL_SUGGEST_DISCOVERABLE_PLUGIN_ALLOWLIST.contains(&plugin_id) {
        return true;
    }

    let Ok(plugin_id) = PluginId::parse(plugin_id) else {
        return false;
    };
    if plugin_id.marketplace_name() != OPENAI_API_CURATED_MARKETPLACE_NAME {
        return false;
    }

    let default_curated_plugin_id = format!(
        "{}@{}",
        plugin_id.plugin_name(),
        OPENAI_CURATED_MARKETPLACE_NAME
    );
    TOOL_SUGGEST_DISCOVERABLE_PLUGIN_ALLOWLIST.contains(&default_curated_plugin_id.as_str())
}
