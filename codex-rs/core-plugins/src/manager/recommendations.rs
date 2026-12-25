//! The plugins recommended to an account by the endpoint.

use super::PluginsConfigInput;
use super::PluginsManager;
use super::remote_plugin_service_config;
use crate::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use crate::remote::RecommendedPluginsMode;
use crate::remote::RemoteInstalledPlugin;
use codex_config::types::ToolSuggestDiscoverableType;
use codex_login::CodexAuth;
use codex_tools::DiscoverablePluginInfo;
use codex_tools::filter_request_plugin_install_discoverable_tools_for_client;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::OnceCell;
use tracing::instrument;
use tracing::warn;
use codex_config::types::ToolSuggestDisabledTool;
use super::super::PluginLoadOutcome;

const RECOMMENDED_PLUGIN_RETRY_COOLDOWN: Duration = Duration::from_secs(15);

#[derive(Clone, Hash, PartialEq, Eq)]
pub(super) struct RecommendedPluginsCacheKey {
    chatgpt_base_url: String,
    account_id: Option<String>,
    chatgpt_user_id: Option<String>,
    is_workspace_account: bool,
    generation: u64,
}

fn recommended_plugins_cache_key(
    config: &PluginsConfigInput,
    auth: Option<&CodexAuth>,
    generation: u64,
) -> RecommendedPluginsCacheKey {
    RecommendedPluginsCacheKey {
        chatgpt_base_url: config.chatgpt_base_url.clone(),
        account_id: auth.and_then(CodexAuth::get_account_id),
        chatgpt_user_id: auth.and_then(CodexAuth::get_chatgpt_user_id),
        is_workspace_account: auth.is_some_and(CodexAuth::is_workspace_account),
        generation,
    }
}

pub(super) struct CachedRecommendations {
    mode: RecommendedPluginsMode,
    retry_after: Option<Instant>,
}

impl PluginsManager {
    pub fn clear_recommended_plugins_cache(&self) {
        let generation = self
            .recommended_plugins_cache_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let mut refreshes = match self.recommended_plugins_refreshes.write() {
            Ok(refreshes) => refreshes,
            Err(err) => err.into_inner(),
        };
        if self
            .recommended_plugins_cache_generation
            .load(Ordering::Acquire)
            != generation
        {
            return;
        }
        refreshes.clear();
        let mut cache = match self.recommended_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if self
            .recommended_plugins_cache_generation
            .load(Ordering::Acquire)
            == generation
        {
            cache.clear();
        }
    }

    pub(super) fn maybe_start_recommended_plugins_refresh(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
    ) {
        let manager = Arc::clone(self);
        let config = config.clone();
        tokio::spawn(async move {
            manager.recommended_plugins_mode_for_config(&config, auth.as_ref()).await;
        });
    }

    #[instrument(target = "codex_core_plugins::manager", level = "trace", skip_all)]
    pub async fn recommended_plugins_mode_for_config(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) -> RecommendedPluginsMode {
        if !auth.is_some() {
            return RecommendedPluginsMode::Legacy;
        }

        let generation = self
            .recommended_plugins_cache_generation
            .load(Ordering::Acquire);
        let cache_key = recommended_plugins_cache_key(config, auth, generation);
        if let Some(cached) = self.cached_recommended_plugins_mode(&cache_key) {
            return cached;
        }

        let refresh = {
            let mut refreshes = match self.recommended_plugins_refreshes.write() {
                Ok(refreshes) => refreshes,
                Err(err) => err.into_inner(),
            };
            if let Some(cached) = self.cached_recommended_plugins_mode(&cache_key) {
                return cached;
            }
            refreshes
                .entry(cache_key.clone())
                .or_insert_with(|| Arc::new(OnceCell::new()))
                .clone()
        };

        let mode = refresh
            .get_or_init(|| async {
                match crate::remote::fetch_recommended_plugins(
                    &remote_plugin_service_config(config),
                    auth,
                )
                .await
                {
                    Ok(mode) => {
                        let mut cache = match self.recommended_plugins_cache.write() {
                            Ok(cache) => cache,
                            Err(err) => err.into_inner(),
                        };
                        if self.recommended_plugins_cache_generation.load(Ordering::Acquire)
                            == generation
                        {
                            cache.insert(cache_key.clone(), CachedRecommendations {
                                mode: mode.clone(),
                                retry_after: None,
                            });
                        }
                        mode
                    }
                    Err(err) => {
                        warn!(
                            target: "codex_core_plugins::manager",
                            error = %err, "failed to load recommended plugins"
                        );
                        let mut cache = self.recommended_plugins_cache.write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if self.recommended_plugins_cache_generation.load(Ordering::Acquire)
                            == generation
                        {
                            let now = Instant::now();
                            cache.retain(|_, value| value.retry_after.is_none_or(|retry| now < retry));
                            cache.insert(cache_key.clone(), CachedRecommendations {
                                mode: RecommendedPluginsMode::Legacy,
                                retry_after: Some(now + RECOMMENDED_PLUGIN_RETRY_COOLDOWN),
                            });
                        }
                        RecommendedPluginsMode::Legacy
                    }
                }
            })
            .await
            .clone();

        let generation_is_current = self
            .recommended_plugins_cache_generation
            .load(Ordering::Acquire)
            == generation;

        let mut refreshes = match self.recommended_plugins_refreshes.write() {
            Ok(refreshes) => refreshes,
            Err(err) => err.into_inner(),
        };
        if refreshes
            .get(&cache_key)
            .is_some_and(|current| Arc::ptr_eq(current, &refresh))
        {
            refreshes.remove(&cache_key);
        }

        if generation_is_current {
            mode
        } else {
            RecommendedPluginsMode::Legacy
        }
    }

    /// Returns endpoint recommendations eligible for installation in the current client.
    /// `None` selects the legacy discovery workflow.
    #[instrument(target = "codex_core_plugins::manager", level = "trace", skip_all)]
    pub async fn recommended_plugin_candidates_for_config(
        self: &Arc<Self>,
        input: RecommendedPluginCandidatesInput<'_>,
    ) -> Option<Vec<DiscoverablePluginInfo>> {
        if !self.workspace_plugins_enabled().await {
            return Some(Vec::new());
        }
        let RecommendedPluginsMode::Endpoint { plugins } = self
            .recommended_plugins_mode_for_config(input.plugins_config, input.auth)
            .await
        else {
            return None;
        };
        if plugins.is_empty() {
            return Some(Vec::new());
        }
        let Some(installed) = self
            .remote_installed_plugins_for_suggestions(input.plugins_config, input.auth)
            .await
        else {
            // Keep endpoint mode selected. A failed fetch is not an empty
            // inventory and must not switch to legacy discovery.
            return Some(Vec::new());
        };
        Some(Self::recommended_candidates(input, plugins, &installed))
    }

    /// Read advisory recommendations without making model readiness depend on a fetch.
    pub fn cached_recommended_plugin_candidates_for_config(
        self: &Arc<Self>,
        input: RecommendedPluginCandidatesInput<'_>,
    ) -> Option<Vec<DiscoverablePluginInfo>> {
        if !self.workspace_access.borrow().enabled {
            return Some(Vec::new());
        }
        if !input.auth.is_some() {
            return None;
        }
        let generation = self
            .recommended_plugins_cache_generation
            .load(Ordering::Acquire);
        let key = recommended_plugins_cache_key(input.plugins_config, input.auth, generation);
        let RecommendedPluginsMode::Endpoint { plugins } = self.cached_recommended_plugins_mode(&key)?
        else {
            return None;
        };
        if plugins.is_empty() {
            return Some(Vec::new());
        }
        let generation = self.remote_installed_plugins_cache_generation.load(Ordering::Acquire);
        let Some(installed) = self.remote_installed_plugins_at_observation(Some(generation), None)
        else {
            // These callers are on the turn readiness path. Start or join the
            // owned refresh without waiting and show no unfiltered candidates.
            if let Some(auth) = input.auth
                && auth.get_account_id().is_some_and(|id| !id.is_empty())
            {
                let _ = self.enqueue_missing_remote_installed_plugins(
                    input.plugins_config, auth, generation,
                );
            }
            return Some(Vec::new());
        };
        Some(Self::recommended_candidates(input, plugins, &installed))
    }

    fn recommended_candidates(
        input: RecommendedPluginCandidatesInput<'_>,
        plugins: Vec<crate::remote::RecommendedPlugin>,
        installed: &[RemoteInstalledPlugin],
    ) -> Vec<DiscoverablePluginInfo> {
        let installed_plugin_ids = input
            .loaded_plugins
            .plugins()
            .iter()
            .map(|plugin| plugin.config_name.as_str())
            .collect::<HashSet<_>>();
        let installed_remote_plugin_ids = installed
            .iter()
            .filter(|plugin| plugin.marketplace_name == REMOTE_GLOBAL_MARKETPLACE_NAME)
            .map(|plugin| plugin.id.as_str())
            .collect::<HashSet<_>>();
        let disabled_plugin_ids = input
            .disabled_tools
            .iter()
            .filter(|tool| tool.kind == ToolSuggestDiscoverableType::Plugin)
            .map(|tool| tool.id.as_str())
            .collect::<HashSet<_>>();

        let candidates = plugins
            .into_iter()
            .filter(|plugin| {
                !installed_plugin_ids.contains(plugin.config_id.as_str())
                    && !installed_remote_plugin_ids.contains(plugin.remote_plugin_id.as_str())
                    && !disabled_plugin_ids.contains(plugin.config_id.as_str())
                    && !disabled_plugin_ids.contains(plugin.remote_plugin_id.as_str())
            })
            .map(|plugin| {
                DiscoverablePluginInfo {
                    id: plugin.config_id,
                    remote_plugin_id: Some(plugin.remote_plugin_id),
                    name: plugin.display_name,
                    description: None,
                    mcp_server_names: Vec::new(),
                }
            })
            .collect();
        filter_request_plugin_install_discoverable_tools_for_client(
            candidates,
            input.app_server_client_name,
        )
    }

    fn cached_recommended_plugins_mode(
        &self,
        cache_key: &RecommendedPluginsCacheKey,
    ) -> Option<RecommendedPluginsMode> {
        let cache = match self.recommended_plugins_cache.read() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        cache.get(cache_key)
            .filter(|entry| entry.retry_after.is_none_or(|retry| Instant::now() < retry))
            .map(|entry| entry.mode.clone())
    }
}

/// Inputs used to select endpoint-backed plugin install candidates.
pub struct RecommendedPluginCandidatesInput<'a> {
    pub plugins_config: &'a PluginsConfigInput,
    pub loaded_plugins: &'a PluginLoadOutcome,
    pub auth: Option<&'a CodexAuth>,
    pub disabled_tools: &'a [ToolSuggestDisabledTool],
    pub app_server_client_name: Option<&'a str>,
}
