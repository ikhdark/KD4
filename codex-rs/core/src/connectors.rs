use std::future::Future;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Weak;
use std::time::Duration;

use async_channel::unbounded;
pub use codex_connectors::AppBranding;
pub use codex_connectors::AppInfo;
pub use codex_connectors::AppMetadata;
use codex_connectors::ConnectorDirectoryCacheContext;
use codex_connectors::ConnectorDirectoryCacheKey;
use codex_connectors::app_is_enabled;
use codex_connectors::apps_config_from_layer_stack;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::ExecServerRuntimePaths;
use codex_protocol::models::PermissionProfile;
use codex_tools::DiscoverableTool;
use tokio_util::sync::CancellationToken;
use tracing::instrument;
use tracing::warn;

use crate::config::Config;
use crate::mcp::McpManager;
use crate::plugins::list_tool_suggest_discoverable_plugins;
use crate::session::INITIAL_SUBMIT_ID;
use codex_config::AppsRequirementsToml;
use codex_config::types::AppsConfigToml;
use codex_config::types::ToolSuggestDiscoverableType;
use codex_core_plugins::PluginsManager;
use codex_features::Feature;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::CodexAppsToolsCache;
use codex_mcp::CodexAppsToolsSnapshot;
use codex_mcp::MCP_TOOL_CODEX_APPS_META_KEY;
use codex_mcp::McpConnectionManager;
use codex_mcp::McpRuntimeContext;
use codex_mcp::ToolInfo;
use codex_mcp::ToolPluginProvenance;
use codex_mcp::compute_auth_statuses;
use codex_mcp::effective_mcp_servers;
use codex_mcp::tool_plugin_provenance;
use codex_protocol::protocol::Product;

const CONNECTORS_READY_TIMEOUT_ON_EMPTY_TOOLS: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct AccessibleConnectorsStatus {
    pub connectors: Vec<AppInfo>,
    pub codex_apps_ready: bool,
}

pub async fn list_accessible_connectors_from_mcp_tools(
    config: &Config,
) -> anyhow::Result<Vec<AppInfo>> {
    Ok(
        list_accessible_connectors_from_mcp_tools_with_options_and_status(
            config, /*force_refetch*/ false,
        )
        .await?
        .connectors,
    )
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn list_tool_suggest_discoverable_tools_with_auth(
    config: &Config,
    plugins_manager: &Arc<PluginsManager>,
    auth: Option<&CodexAuth>,
    accessible_connectors: &[AppInfo],
    loaded_plugin_app_connector_ids: &[String],
) -> anyhow::Result<Vec<DiscoverableTool>> {
    let connector_ids = tool_suggest_connector_ids(config, loaded_plugin_app_connector_ids);
    let directory_connectors = codex_connectors::merge::merge_plugin_connectors(
        cached_directory_connectors_for_tool_suggest_with_auth(config, auth).await,
        connector_ids.iter().cloned(),
    );
    let discoverable_connectors =
        codex_connectors::filter::filter_tool_suggest_discoverable_connectors(
            directory_connectors,
            accessible_connectors,
            &connector_ids,
        )
        .into_iter()
        .map(DiscoverableTool::from);
    let discoverable_plugins = list_tool_suggest_discoverable_plugins(
        config,
        plugins_manager,
        auth,
        loaded_plugin_app_connector_ids,
    )
    .await?
    .into_iter()
    .map(DiscoverableTool::from);
    Ok(discoverable_connectors
        .chain(discoverable_plugins)
        .collect())
}

pub async fn list_cached_accessible_connectors_from_mcp_tools(
    config: &Config,
) -> Option<Vec<AppInfo>> {
    let tools_cache = CodexAppsToolsCache::shared();
    list_cached_accessible_connectors_from_tools_cache(config, &tools_cache, None).await
}

pub async fn list_cached_accessible_connectors_from_mcp_tools_with_mcp_manager(
    config: &Config,
    mcp_manager: &McpManager,
) -> Option<Vec<AppInfo>> {
    let tools_cache = mcp_manager.codex_apps_tools_cache();
    list_cached_accessible_connectors_from_tools_cache(config, &tools_cache, Some(mcp_manager))
        .await
}

async fn list_cached_accessible_connectors_from_tools_cache(
    config: &Config,
    tools_cache: &CodexAppsToolsCache,
    mcp_manager: Option<&McpManager>,
) -> Option<Vec<AppInfo>> {
    let auth_manager =
        AuthManager::shared_from_config(config, /*enable_codex_api_key_env*/ false).await;
    let auth = auth_manager.auth().await;
    if !config
        .features
        .apps_enabled_for_auth(auth.as_ref().is_some_and(CodexAuth::uses_codex_backend))
    {
        return Some(Vec::new());
    }
    let standalone_manager;
    let mcp_manager = match mcp_manager {
        Some(manager) => manager,
        None => {
            standalone_manager =
                McpManager::new(connector_discovery_plugins_manager(config, &auth_manager));
            &standalone_manager
        }
    };
    let mcp_config = mcp_manager.runtime_config(config).await;
    // Snapshot tools are raw; resolve plugin provenance at read time like the
    // fresh-snapshot reader below.
    let tool_plugin_provenance = tool_plugin_provenance(&mcp_config);
    tools_cache
        .current_snapshot(
            config.codex_home.to_path_buf(),
            mcp_config.codex_apps_tools_cache_key(auth.as_ref()),
        )
        .await
        .map(|snapshot| {
            with_app_plugin_sources(
                accessible_connectors_status_from_tools_snapshot(&snapshot).connectors,
                &tool_plugin_provenance,
            )
        })
}

pub async fn list_accessible_connectors_from_mcp_tools_with_options(
    config: &Config,
    force_refetch: bool,
) -> anyhow::Result<Vec<AppInfo>> {
    Ok(
        list_accessible_connectors_from_mcp_tools_with_options_and_status(config, force_refetch)
            .await?
            .connectors,
    )
}

pub async fn list_accessible_connectors_from_mcp_tools_with_options_and_status(
    config: &Config,
    force_refetch: bool,
) -> anyhow::Result<AccessibleConnectorsStatus> {
    // Standalone discovery for callers without persistent managers. App-server
    // callers reuse their managers through the with_mcp_manager entry point.
    let auth_manager =
        AuthManager::shared_from_config(config, /*enable_codex_api_key_env*/ false).await;
    let plugins_manager = connector_discovery_plugins_manager(config, auth_manager.as_ref());
    let mcp_manager = Arc::new(McpManager::new(plugins_manager));
    list_accessible_connectors_with_generation_inner(
        config, force_refetch, auth_manager, mcp_manager, async {
            let paths = ExecServerRuntimePaths::from_optional_path(config.codex_self_exe.clone())?;
            let manager = EnvironmentManager::from_codex_home_with_http_client_factory(
                config.codex_home.clone(), Some(paths), config.http_client_factory(),
            ).await?;
            Ok(Arc::new(manager))
        },
    ).await.map(|(status, _)| status)
}

pub async fn list_accessible_connectors_from_mcp_tools_with_environment_manager(
    config: &Config,
    force_refetch: bool,
    environment_manager: Arc<EnvironmentManager>,
) -> anyhow::Result<AccessibleConnectorsStatus> {
    let auth_manager =
        AuthManager::shared_from_config(config, /*enable_codex_api_key_env*/ false).await;
    let plugins_manager = connector_discovery_plugins_manager(config, auth_manager.as_ref());
    let mcp_manager = Arc::new(McpManager::new(plugins_manager));
    list_accessible_connectors_from_mcp_tools_with_mcp_manager(
        config,
        force_refetch,
        environment_manager,
        mcp_manager,
    )
    .await
}

fn connector_discovery_plugins_manager(
    config: &Config,
    auth_manager: &AuthManager,
) -> Arc<PluginsManager> {
    Arc::new(PluginsManager::new_with_options(
        config.codex_home.to_path_buf(),
        Some(Product::Codex),
        auth_manager.get_api_auth_mode(),
    ))
}

/// Identifies the live MCP tools and effective plugin provenance used to project
/// accessible apps. The derived catalog does not retain the raw tool list.
pub struct AccessibleConnectorsGeneration {
    tools: Weak<CodexAppsToolsSnapshot>,
    provenance: ToolPluginProvenance,
}

impl AccessibleConnectorsGeneration {
    pub fn matches(&self, other: &Self) -> bool {
        self.tools.ptr_eq(&other.tools) && self.provenance == other.provenance
    }
}

fn accessible_connectors_generation(
    snapshot: &Arc<CodexAppsToolsSnapshot>,
    provenance: ToolPluginProvenance,
) -> Option<AccessibleConnectorsGeneration> {
    snapshot
        .is_fresh_for(codex_connectors::CONNECTORS_CACHE_TTL)
        .then(|| AccessibleConnectorsGeneration {
            tools: Arc::downgrade(snapshot),
            provenance,
        })
}

/// Checks the same auth/catalog route and freshness as normal discovery
/// without projecting the tools into a connector list.
pub async fn current_accessible_connectors_generation(
    config: &Config,
    auth: &CodexAuth,
    mcp_manager: &McpManager,
) -> Option<AccessibleConnectorsGeneration> {
    if !config.features.apps_enabled_for_auth(auth.uses_codex_backend()) {
        return None;
    }
    let mcp_config = mcp_manager.runtime_config(config).await;
    let snapshot = mcp_manager
        .codex_apps_tools_cache()
        .current_snapshot(
            config.codex_home.to_path_buf(),
            mcp_config.codex_apps_tools_cache_key(Some(auth)),
        )
        .await?;
    accessible_connectors_generation(&snapshot, tool_plugin_provenance(&mcp_config))
}

pub async fn list_accessible_connectors_from_mcp_tools_with_mcp_manager(
    config: &Config,
    force_refetch: bool,
    environment_manager: Arc<EnvironmentManager>,
    mcp_manager: Arc<McpManager>,
) -> anyhow::Result<AccessibleConnectorsStatus> {
    list_accessible_connectors_with_generation(
        config,
        force_refetch,
        environment_manager,
        mcp_manager,
    )
    .await
    .map(|(status, _)| status)
}

/// Loads accessible connectors and identifies the exact shared live tools used,
/// if the result was produced from a ready, fresh owner generation.
pub async fn list_accessible_connectors_with_generation(
    config: &Config,
    force_refetch: bool,
    environment_manager: Arc<EnvironmentManager>,
    mcp_manager: Arc<McpManager>,
) -> anyhow::Result<(AccessibleConnectorsStatus, Option<AccessibleConnectorsGeneration>)> {
    let auth_manager =
        AuthManager::shared_from_config(config, /*enable_codex_api_key_env*/ false).await;
    list_accessible_connectors_with_generation_inner(
        config, force_refetch, auth_manager, mcp_manager, async { Ok(environment_manager) },
    ).await
}

async fn list_accessible_connectors_with_generation_inner(
    config: &Config,
    force_refetch: bool,
    auth_manager: Arc<AuthManager>,
    mcp_manager: Arc<McpManager>,
    environment_manager: impl Future<Output = anyhow::Result<Arc<EnvironmentManager>>>,
) -> anyhow::Result<(AccessibleConnectorsStatus, Option<AccessibleConnectorsGeneration>)> {
    let auth = auth_manager.auth().await;
    if !config
        .features
        .apps_enabled_for_auth(auth.as_ref().is_some_and(CodexAuth::uses_codex_backend))
    {
        return Ok((
            AccessibleConnectorsStatus {
                connectors: Vec::new(),
                codex_apps_ready: true,
            },
            None,
        ));
    }
    let tools_cache = mcp_manager.codex_apps_tools_cache();
    let mcp_config = mcp_manager.runtime_config(config).await;
    let tools_cache_key = mcp_config.codex_apps_tools_cache_key(auth.as_ref());
    let tool_plugin_provenance = tool_plugin_provenance(&mcp_config);
    if !force_refetch
        && let Some(snapshot) = tools_cache
            .current_snapshot(config.codex_home.to_path_buf(), tools_cache_key.clone())
            .await
        && snapshot.is_fresh_for(codex_connectors::CONNECTORS_CACHE_TTL)
    {
        let mut cached_status = accessible_connectors_status_from_tools_snapshot(&snapshot);
        cached_status.connectors =
            with_app_plugin_sources(cached_status.connectors, &tool_plugin_provenance);
        let generation = accessible_connectors_generation(&snapshot, tool_plugin_provenance);
        return Ok((cached_status, generation));
    }

    let mut mcp_servers = effective_mcp_servers(&mcp_config, auth.as_ref());
    mcp_servers.retain(|name, _| name == CODEX_APPS_MCP_SERVER_NAME);
    if mcp_servers.is_empty() {
        return Ok((
            AccessibleConnectorsStatus {
                connectors: Vec::new(),
                codex_apps_ready: true,
            },
            None,
        ));
    }

    let runtime_context =
        McpRuntimeContext::new(environment_manager.await?, config.cwd.to_path_buf());
    let auth_status_entries = compute_auth_statuses(
        mcp_servers.iter(),
        &config.codex_home,
        config.mcp_oauth_credentials_store_mode,
        config.auth_keyring_backend_kind(),
        auth.as_ref(),
        &runtime_context,
    )
    .await;

    let (tx_event, rx_event) = unbounded();
    drop(rx_event);

    let cancel_token = CancellationToken::new();
    let codex_apps_auth_manager =
        codex_mcp::host_owned_codex_apps_enabled(&mcp_config, auth.as_ref())
            .then(|| Arc::clone(&auth_manager));
    let mcp_connection_manager = McpConnectionManager::new(
        &mcp_servers,
        config.mcp_oauth_credentials_store_mode,
        config.auth_keyring_backend_kind(),
        auth_status_entries,
        &config.permissions.approval_policy,
        INITIAL_SUBMIT_ID.to_owned(),
        tx_event,
        cancel_token.clone(),
        PermissionProfile::default(),
        // Connector discovery is threadless. Use an actually configured env if
        // one exists, but do not reintroduce the old hidden-local fallback.
        runtime_context,
        config.codex_home.to_path_buf(),
        tools_cache.clone(),
        tools_cache_key.clone(),
        mcp_config.prefix_mcp_tool_names,
        mcp_config.client_elicitation_capability,
        /*supports_openai_form_elicitation*/ false,
        ToolPluginProvenance::default(),
        auth.as_ref(),
        codex_apps_auth_manager,
        /*elicitation_lifecycle*/ None,
        codex_mcp::ElicitationRequestRouter::default(),
        /*previous_manager*/ None,
    )
    .await;

    let refreshed_tools = if force_refetch {
        match mcp_connection_manager
            .hard_refresh_codex_apps_tools_cache()
            .await
        {
            Ok(tools) => Some(tools),
            Err(err) => {
                warn!(
                    "failed to force-refresh tools for MCP server '{CODEX_APPS_MCP_SERVER_NAME}', using cached/startup tools: {err:#}"
                );
                None
            }
        }
    } else {
        None
    };
    let refreshed_tools_succeeded = refreshed_tools.is_some();

    let mut tools = if let Some(tools) = refreshed_tools {
        Arc::new(tools)
    } else {
        mcp_connection_manager.list_all_tools_snapshot().await
    };
    let mut should_reload_tools = false;
    let mut codex_apps_ready = if refreshed_tools_succeeded {
        true
    } else if let Some(cfg) = mcp_servers.get(CODEX_APPS_MCP_SERVER_NAME) {
        let immediate_ready = mcp_connection_manager
            .wait_for_server_ready(CODEX_APPS_MCP_SERVER_NAME, Duration::ZERO)
            .await;
        if immediate_ready {
            true
        } else if tools.is_empty() {
            let timeout = cfg
                .configured_config()
                .and_then(|config| config.startup_timeout_sec)
                .unwrap_or(CONNECTORS_READY_TIMEOUT_ON_EMPTY_TOOLS);
            let ready = mcp_connection_manager
                .wait_for_server_ready(CODEX_APPS_MCP_SERVER_NAME, timeout)
                .await;
            should_reload_tools = ready;
            ready
        } else {
            false
        }
    } else {
        false
    };
    if should_reload_tools {
        tools = mcp_connection_manager.list_all_tools_snapshot().await;
    }
    if codex_apps_ready {
        cancel_token.cancel();
    }

    mcp_connection_manager.shutdown().await;
    let snapshot = tools_cache
        .current_snapshot(config.codex_home.to_path_buf(), tools_cache_key)
        .await;
    let live_snapshot = snapshot.as_ref().filter(|snapshot| snapshot.codex_apps_ready());
    let tools = if let Some(snapshot) = live_snapshot {
        codex_apps_ready = true;
        snapshot.tools()
    } else {
        tools.as_slice()
    };
    let accessible_connectors = with_app_plugin_sources(
        accessible_connectors_for_app_list_from_mcp_tools(tools),
        &tool_plugin_provenance,
    );
    let generation = live_snapshot
        .and_then(|snapshot| accessible_connectors_generation(snapshot, tool_plugin_provenance));
    Ok((
        AccessibleConnectorsStatus {
            connectors: accessible_connectors,
            codex_apps_ready,
        },
        generation,
    ))
}

fn accessible_connectors_status_from_tools_snapshot(
    snapshot: &CodexAppsToolsSnapshot,
) -> AccessibleConnectorsStatus {
    accessible_connectors_status_from_tools(snapshot.tools(), snapshot.codex_apps_ready())
}

fn accessible_connectors_status_from_tools(
    tools: &[ToolInfo],
    codex_apps_ready: bool,
) -> AccessibleConnectorsStatus {
    AccessibleConnectorsStatus {
        connectors: accessible_connectors_for_app_list_from_mcp_tools(tools),
        codex_apps_ready,
    }
}

fn tool_suggest_connector_ids(
    config: &Config,
    loaded_plugin_app_connector_ids: &[String],
) -> HashSet<String> {
    let mut connector_ids = loaded_plugin_app_connector_ids
        .iter()
        .cloned()
        .collect::<HashSet<_>>();
    connector_ids.extend(
        config
            .tool_suggest
            .discoverables
            .iter()
            .filter(|discoverable| discoverable.kind == ToolSuggestDiscoverableType::Connector)
            .map(|discoverable| discoverable.id.clone()),
    );
    let disabled_connector_ids = config
        .tool_suggest
        .disabled_tools
        .iter()
        .filter(|disabled_tool| disabled_tool.kind == ToolSuggestDiscoverableType::Connector)
        .map(|disabled_tool| disabled_tool.id.as_str())
        .collect::<HashSet<_>>();
    connector_ids.retain(|connector_id| !disabled_connector_ids.contains(connector_id.as_str()));
    connector_ids
}

#[instrument(level = "trace", skip_all)]
async fn cached_directory_connectors_for_tool_suggest_with_auth(
    config: &Config,
    auth: Option<&CodexAuth>,
) -> Vec<AppInfo> {
    if !config.features.enabled(Feature::Apps) {
        return Vec::new();
    }

    let loaded_auth;
    let auth = if let Some(auth) = auth {
        Some(auth)
    } else {
        let auth_manager =
            AuthManager::shared_from_config(config, /*enable_codex_api_key_env*/ false).await;
        loaded_auth = auth_manager.auth().await;
        loaded_auth.as_ref()
    };
    let Some(auth) = auth.filter(|auth| auth.uses_codex_backend()) else {
        return Vec::new();
    };

    let account_id = match auth.get_account_id() {
        Some(account_id) if !account_id.is_empty() => account_id,
        _ => return Vec::new(),
    };
    let is_workspace_account = auth.is_workspace_account();
    let cache_context = ConnectorDirectoryCacheContext::new(
        config.codex_home.to_path_buf(),
        ConnectorDirectoryCacheKey::new(
            config.chatgpt_base_url.clone(),
            Some(account_id),
            auth.get_chatgpt_user_id(),
            is_workspace_account,
        ),
    );

    codex_connectors::cached_directory_connectors_async(cache_context)
        .await
        .unwrap_or_default()
}

pub(crate) fn accessible_connectors_from_mcp_tools(mcp_tools: &[ToolInfo]) -> Vec<AppInfo> {
    collect_accessible_connectors_from_mcp_tools(mcp_tools.iter())
}

fn collect_accessible_connectors_from_mcp_tools<'a>(
    mcp_tools: impl Iterator<Item = &'a ToolInfo>,
) -> Vec<AppInfo> {
    // ToolInfo already carries plugin provenance, so app-level plugin sources
    // can be derived here instead of requiring a separate enrichment pass.
    let tools = mcp_tools.filter_map(|tool| {
        if tool.server_name != CODEX_APPS_MCP_SERVER_NAME {
            return None;
        }
        let connector_id = tool.connector_id.as_deref()?;
        Some(codex_connectors::accessible::AccessibleConnectorTool {
            connector_id: connector_id.to_string(),
            connector_name: tool.connector_name.clone(),
            connector_description: tool.namespace_description.clone(),
            plugin_display_names: tool.plugin_display_names.clone(),
        })
    });
    codex_connectors::accessible::collect_accessible_connectors(tools)
}

fn accessible_connectors_for_app_list_from_mcp_tools(mcp_tools: &[ToolInfo]) -> Vec<AppInfo> {
    let non_synthetic_tools = mcp_tools.iter().filter(|tool| {
        !codex_connectors::connector_tool_is_synthetic(
            tool.tool
                .meta
                .as_deref()
                .and_then(|meta| meta.get(MCP_TOOL_CODEX_APPS_META_KEY)),
        )
    });
    collect_accessible_connectors_from_mcp_tools(non_synthetic_tools)
}

#[derive(PartialEq)]
pub struct AppListPolicy {
    user: Option<AppsConfigToml>,
    requirements: Option<AppsRequirementsToml>,
}

impl AppListPolicy {
    pub fn from_config(config: &Config) -> anyhow::Result<Self> {
        Ok(Self {
            user: apps_config_from_layer_stack(&config.config_layer_stack)?,
            requirements: config.config_layer_stack.requirements_toml().apps.clone(),
        })
    }

    pub fn apply(&self, connectors: Vec<AppInfo>) -> Vec<AppInfo> {
        apply_app_list_policy(connectors, self.user.as_ref(), self.requirements.as_ref())
    }
}

fn apply_app_list_policy(
    mut connectors: Vec<AppInfo>,
    user_apps_config: Option<&AppsConfigToml>,
    requirements_apps_config: Option<&AppsRequirementsToml>,
) -> Vec<AppInfo> {
    if user_apps_config.is_none() && requirements_apps_config.is_none() {
        return connectors;
    }

    for connector in &mut connectors {
        let Some(connector_id) = codex_connectors::canonical_connector_id(&connector.id) else {
            connector.is_enabled = false;
            continue;
        };
        if let Some(apps_config) = user_apps_config
            && (apps_config.default.is_some() || apps_config.apps.contains_key(connector_id))
        {
            connector.is_enabled = app_is_enabled(apps_config, Some(connector_id));
        }

        if requirements_apps_config
            .and_then(|apps| apps.apps.get(connector_id))
            .is_some_and(|app| app.enabled == Some(false))
        {
            connector.is_enabled = false;
        }
    }

    connectors
}

pub fn with_app_enabled_state(mut connectors: Vec<AppInfo>, config: &Config) -> Vec<AppInfo> {
    match apps_config_from_layer_stack(&config.config_layer_stack) {
        Ok(user_apps_config) => apply_app_list_policy(
            connectors,
            user_apps_config.as_ref(),
            config.config_layer_stack.requirements_toml().apps.as_ref(),
        ),
        Err(error) => {
            tracing::warn!(%error, "disabling app availability because its policy is invalid");
            for connector in &mut connectors {
                connector.is_enabled = false;
            }
            connectors
        }
    }
}

pub fn with_app_plugin_sources(
    mut connectors: Vec<AppInfo>,
    tool_plugin_provenance: &ToolPluginProvenance,
) -> Vec<AppInfo> {
    for connector in &mut connectors {
        connector.plugin_display_names = tool_plugin_provenance
            .plugin_display_names_for_connector_id(connector.id.as_str())
            .to_vec();
    }
    connectors
}
