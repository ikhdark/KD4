pub use auth::McpAuthStatusEntry;
pub use auth::McpOAuthLoginConfig;
pub use auth::McpOAuthLoginSupport;
pub use auth::McpOAuthScopesSource;
pub use auth::ResolvedMcpOAuthScopes;
pub use auth::compute_auth_statuses;
pub use auth::compute_cached_auth_statuses;
pub use auth::discover_supported_scopes;
pub use auth::discover_supported_scopes_with_http_client;
pub use auth::oauth_login_support;
pub use auth::oauth_login_support_with_http_client;
pub use auth::resolve_oauth_scopes;
pub use auth::should_retry_without_scopes;

pub(crate) mod auth;
mod status_session;
pub use status_session::McpStatusSessionCache;
pub use status_session::McpStatusSessionRequest;

use std::collections::HashMap;
use std::collections::HashSet;
use std::env;
use std::path::PathBuf;
use std::time::Duration;

use async_channel::unbounded;
use codex_config::Constrained;
use codex_config::McpServerAuth;
use codex_config::McpServerConfig;
use codex_config::McpServerTransportConfig;
use codex_config::canonicalize_chatgpt_base_url;
use codex_config::types::AppToolApproval;
use codex_config::types::AuthKeyringBackendKind;
use codex_config::types::OAuthCredentialsStoreMode;
use codex_connectors::ConnectorSnapshot;
use codex_login::CodexAuth;
use codex_model_provider::CHATGPT_CODEX_BASE_URL;
use codex_protocol::mcp::McpServerInfo;
use codex_protocol::mcp::Resource;
use codex_protocol::mcp::ResourceTemplate;
use codex_protocol::mcp::Tool;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::McpAuthStatus;
use futures::FutureExt;
use rmcp::model::ElicitationCapability;
use rmcp::model::ReadResourceRequestParams;
use rmcp::model::ReadResourceResult;
use tokio_util::sync::CancellationToken;

use crate::ResolvedMcpCatalog;
use crate::codex_apps_cache::CodexAppsToolsCache;
use crate::codex_apps_cache::DEFAULT_CODEX_APPS_MCP_PRODUCT_SKU;
use crate::codex_apps_cache::codex_apps_tools_cache_key;
use crate::connection_manager::McpConnectionManager;
use crate::connection_manager::McpServerCollectionError;
use crate::connection_manager::StatusCatalogRefreshError;
use crate::runtime::McpRuntimeContext;
use crate::server::EffectiveMcpServer;

pub const CODEX_APPS_MCP_SERVER_NAME: &str = "codex_apps";
/// Separator shared by model-name budgeting and legacy hook names.
pub const MCP_TOOL_NAME_DELIMITER: &str = "__";
/// Historical wire prefix retained for MCP hooks and prefixed model names.
pub const LEGACY_MCP_TOOL_NAME_PREFIX: &str = "mcp__";
const CODEX_CONNECTORS_TOKEN_ENV_VAR: &str = "CODEX_CONNECTORS_TOKEN";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum McpSnapshotDetail {
    #[default]
    Full,
    ToolsAndAuthOnly,
}

impl McpSnapshotDetail {
    fn include_resources(self) -> bool {
        matches!(self, Self::Full)
    }
}

pub fn qualified_mcp_tool_name_prefix(server_name: &str) -> String {
    sanitize_responses_api_tool_name(&format!(
        "{LEGACY_MCP_TOOL_NAME_PREFIX}{server_name}{MCP_TOOL_NAME_DELIMITER}"
    ))
}

/// Returns true when MCP permission prompts should resolve as approved instead
/// of being shown to the user.
pub fn mcp_permission_prompt_is_auto_approved(
    approval_policy: AskForApproval,
    permission_profile: &PermissionProfile,
    context: McpPermissionPromptAutoApproveContext,
) -> bool {
    if context.tool_approval_mode == Some(AppToolApproval::Approve) {
        return true;
    }

    if approval_policy != AskForApproval::Never {
        return false;
    }

    match permission_profile {
        PermissionProfile::Disabled | PermissionProfile::External { .. } => true,
        PermissionProfile::Managed { file_system, .. } => {
            file_system.to_sandbox_policy().has_full_disk_write_access()
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct McpPermissionPromptAutoApproveContext {
    pub tool_approval_mode: Option<AppToolApproval>,
}

/// MCP runtime settings derived from `codex_core::config::Config`.
///
/// This struct should contain only long-lived configuration values that the
/// `codex-mcp` crate needs to construct server transports, enforce MCP
/// approval/sandbox policy, locate OAuth state, and merge plugin-provided MCP
/// servers. Request-scoped or auth-scoped state should not be stored here;
/// thread those values explicitly into runtime entry points such as
/// [`effective_mcp_servers`] and snapshot collection helpers so config objects
/// do not go stale when auth changes.
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// Base URL for ChatGPT-hosted app MCP servers, copied from the root config.
    pub chatgpt_base_url: String,
    /// Optional product SKU forwarded to the host-owned apps MCP server.
    pub apps_mcp_product_sku: Option<String>,
    /// Codex home directory used for MCP OAuth state and app-tool cache files.
    pub codex_home: PathBuf,
    /// Preferred credential store for MCP OAuth tokens.
    pub mcp_oauth_credentials_store_mode: OAuthCredentialsStoreMode,
    /// Backend used when MCP OAuth storage is configured for keyring-backed persistence.
    pub auth_keyring_backend_kind: AuthKeyringBackendKind,
    /// Optional fixed localhost callback port for MCP OAuth login.
    pub mcp_oauth_callback_port: Option<u16>,
    /// Optional OAuth redirect URI override for MCP login.
    pub mcp_oauth_callback_url: Option<String>,
    /// Whether skill MCP dependency installation prompts are enabled.
    pub skill_mcp_dependency_install_enabled: bool,
    /// Approval policy used for MCP tool calls and MCP elicitation requests.
    pub approval_policy: Constrained<AskForApproval>,
    /// Whether the app MCP integration is enabled by config.
    ///
    /// ChatGPT auth is checked separately before a materialized host-owned Apps
    /// server can be used.
    pub apps_enabled: bool,
    /// Whether model-visible MCP tool namespaces should keep the legacy
    /// `mcp__` prefix.
    pub prefix_mcp_tool_names: bool,
    /// Client-side elicitation capabilities advertised during MCP initialization.
    pub client_elicitation_capability: ElicitationCapability,
    /// Resolved MCP registrations keyed by logical server name.
    pub mcp_server_catalog: ResolvedMcpCatalog,
    /// Plugin declarations used to attribute connector tools to plugin display names.
    /// MCP registrations retain their own package attribution in the catalog.
    pub connector_snapshot: ConnectorSnapshot,
}

impl McpConfig {
    /// Cache identity follows the materialized host-owned registration.
    pub fn codex_apps_tools_cache_key(
        &self,
        auth: Option<&CodexAuth>,
    ) -> crate::CodexAppsToolsCacheKey {
        let mut key = codex_apps_tools_cache_key(
            auth,
            &self.chatgpt_base_url,
            self.apps_mcp_product_sku.as_deref(),
        );
        if host_owned_codex_apps_enabled(self, auth)
            && let Some(server) = self.mcp_server_catalog.server(CODEX_APPS_MCP_SERVER_NAME)
            && server.is_host_owned_apps(CODEX_APPS_MCP_SERVER_NAME)
            && codex_apps_transport_uses_account_cache(server.config())
        {
            return key.for_server(server.config());
        }
        // A same-name custom registration is not this account's Apps cache,
        // even if it points to the same URL.
        key.cacheable = false;
        key
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolPluginProvenance {
    plugin_display_names_by_connector_id: HashMap<String, Vec<String>>,
    plugin_display_names_by_mcp_server_name: HashMap<String, Vec<String>>,
    plugin_ids_by_mcp_server_name: HashMap<String, String>,
    selected_plugin_mcp_server_names: HashSet<String>,
}

impl ToolPluginProvenance {
    pub fn plugin_display_names_for_connector_id(&self, connector_id: &str) -> &[String] {
        self.plugin_display_names_by_connector_id
            .get(connector_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn plugin_display_names_for_mcp_server_name(&self, server_name: &str) -> &[String] {
        self.plugin_display_names_by_mcp_server_name
            .get(server_name)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn plugin_id_for_mcp_server_name(&self, server_name: &str) -> Option<&str> {
        self.plugin_ids_by_mcp_server_name
            .get(server_name)
            .map(String::as_str)
    }

    pub(crate) fn is_selected_plugin_mcp_server(&self, server_name: &str) -> bool {
        self.selected_plugin_mcp_server_names.contains(server_name)
    }

    fn from_config(config: &McpConfig) -> Self {
        Self::for_servers(config, None)
    }

    fn for_servers(config: &McpConfig, servers: Option<&HashMap<String, EffectiveMcpServer>>) -> Self {
        let includes = |name: &str| servers.is_none_or(|servers| servers.contains_key(name));
        let mut tool_plugin_provenance = Self::default();
        for connector_id in config.connector_snapshot.connector_ids().iter().filter(|_| includes(CODEX_APPS_MCP_SERVER_NAME)) {
            tool_plugin_provenance
                .plugin_display_names_by_connector_id
                .insert(
                    connector_id.0.clone(),
                    config
                        .connector_snapshot
                        .plugin_display_names_for_connector_id(&connector_id.0)
                        .to_vec(),
                );
        }

        for (server_name, attribution) in config
            .mcp_server_catalog
            .plugin_attributions()
            .filter(|(name, _)| includes(name))
        {
            tool_plugin_provenance
                .plugin_display_names_by_mcp_server_name
                .insert(
                    server_name.to_owned(),
                    vec![attribution.display_name().to_string()],
                );
            tool_plugin_provenance
                .plugin_ids_by_mcp_server_name
                .insert(server_name.to_owned(), attribution.plugin_id().to_string());
        }
        tool_plugin_provenance
            .selected_plugin_mcp_server_names
            .extend(
                config
                    .mcp_server_catalog
                    .selected_plugin_server_names()
                    .filter(|name| includes(name))
                    .map(str::to_string),
            );

        for plugin_names in tool_plugin_provenance
            .plugin_display_names_by_connector_id
            .values_mut()
            .chain(
                tool_plugin_provenance
                    .plugin_display_names_by_mcp_server_name
                    .values_mut(),
            )
        {
            plugin_names.sort_unstable();
            plugin_names.dedup();
        }
        tool_plugin_provenance
    }
}

pub fn host_owned_codex_apps_enabled(config: &McpConfig, auth: Option<&CodexAuth>) -> bool {
    config.apps_enabled && auth.is_some_and(CodexAuth::uses_codex_backend)
}

pub fn configured_mcp_servers(config: &McpConfig) -> HashMap<String, McpServerConfig> {
    config.mcp_server_catalog.configured_servers()
}

pub fn effective_mcp_servers(
    config: &McpConfig,
    auth: Option<&CodexAuth>,
) -> HashMap<String, EffectiveMcpServer> {
    effective_mcp_servers_from_configured(configured_mcp_servers(config), config, auth)
}

/// Converts a materialized server map to its auth-gated runtime view.
///
/// Compatibility built-ins and extension overlays must already be reflected in
/// `configured_servers`; this function does not synthesize missing servers.
pub fn effective_mcp_servers_from_configured(
    configured_servers: HashMap<String, McpServerConfig>,
    config: &McpConfig,
    auth: Option<&CodexAuth>,
) -> HashMap<String, EffectiveMcpServer> {
    let mut servers = configured_servers
        .into_iter()
        .map(|(name, mut server)| {
            let host_owned_apps = config
                .mcp_server_catalog
                .server(&name)
                .is_some_and(|registration| {
                    registration.is_host_owned_apps(&name) && registration.config() == &server
                });
            if matches!(server.auth, McpServerAuth::ChatGpt)
                && !transport_uses_chatgpt_origin(&server)
            {
                server.auth = McpServerAuth::OAuth;
            }
            let server = if host_owned_apps {
                EffectiveMcpServer::host_owned_apps(server)
            } else {
                EffectiveMcpServer::configured(server)
            };
            (name, server)
        })
        .collect::<HashMap<_, _>>();
    if !host_owned_codex_apps_enabled(config, auth) {
        servers.retain(|_, server| !server.is_host_owned_apps());
    }
    servers
}

fn effective_selected_mcp_servers<'a>(
    config: &McpConfig,
    auth: Option<&CodexAuth>,
    names: impl IntoIterator<Item = &'a str>,
) -> HashMap<String, EffectiveMcpServer> {
    let configured = names.into_iter().filter_map(|name| {
        config.mcp_server_catalog.server(name)
            .map(|server| (name.to_owned(), server.config().clone()))
    }).collect();
    effective_mcp_servers_from_configured(configured, config, auth)
}

fn transport_uses_chatgpt_origin(config: &McpServerConfig) -> bool {
    let McpServerTransportConfig::StreamableHttp { url, .. } = &config.transport else {
        return false;
    };
    match (url::Url::parse(url), url::Url::parse(CHATGPT_CODEX_BASE_URL)) {
        (Ok(server), Ok(host)) => {
            matches!(server.scheme(), "http" | "https") && server.origin() == host.origin()
        }
        _ => false,
    }
}

pub(crate) fn codex_apps_transport_uses_account_cache(config: &McpServerConfig) -> bool {
    config.enabled
        && matches!(config.auth, McpServerAuth::ChatGpt)
        && config.environment_id == codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID
        && transport_uses_chatgpt_origin(config)
        && matches!(&config.transport,
            McpServerTransportConfig::StreamableHttp {
                bearer_token_env_var: None, env_http_headers, http_headers, ..
            } if env_http_headers.as_ref().is_none_or(HashMap::is_empty)
                && http_headers.as_ref().is_none_or(|headers| headers.keys().all(|name|
                    name.eq_ignore_ascii_case("x-openai-product-sku")
                        || name.eq_ignore_ascii_case("originator")))
        )
}

pub fn tool_plugin_provenance(config: &McpConfig) -> ToolPluginProvenance {
    ToolPluginProvenance::from_config(config)
}

pub async fn read_mcp_resource(
    config: &McpConfig,
    auth: Option<&CodexAuth>,
    runtime_context: McpRuntimeContext,
    codex_apps_tools_cache: CodexAppsToolsCache,
    server: &str,
    uri: &str,
) -> anyhow::Result<ReadResourceResult> {
    let mcp_servers = effective_selected_mcp_servers(config, auth, std::iter::once(server));
    // Preserve local credential diagnostics without making network discovery a
    // prerequisite for reads. The manager discovers auth only if startup needs it.
    let auth_statuses = compute_cached_auth_statuses(
        mcp_servers.iter(),
        &config.codex_home,
        config.mcp_oauth_credentials_store_mode,
        config.auth_keyring_backend_kind,
        auth,
        &runtime_context,
    )
    .await;
    let (tx_event, rx_event) = unbounded();
    drop(rx_event);
    let cancel_token = CancellationToken::new();
    let _cancel_on_exit = cancel_token.clone().drop_guard();
    let manager = McpConnectionManager::new_with_tool_discovery(
        &mcp_servers,
        config.mcp_oauth_credentials_store_mode,
        config.auth_keyring_backend_kind,
        auth_statuses,
        &config.approval_policy,
        String::new(),
        tx_event,
        cancel_token.clone(),
        PermissionProfile::default(),
        runtime_context,
        config.codex_home.clone(),
        codex_apps_tools_cache,
        config.codex_apps_tools_cache_key(auth),
        config.prefix_mcp_tool_names,
        config.client_elicitation_capability.clone(),
        /*supports_openai_form_elicitation*/ false,
        ToolPluginProvenance::default(),
        auth,
        /*codex_apps_auth_manager*/ None,
        /*elicitation_lifecycle*/ None,
        crate::elicitation::ElicitationRequestRouter::default(),
        /*previous_manager*/ None,
        /*discover_tools*/ false,
        /*status_auth_checks*/ None,
    )
    .await;

    let result = manager
        .read_resource(server, ReadResourceRequestParams::new(uri))
        .await;
    cancel_token.cancel();
    result
}

#[derive(Debug, Clone)]
pub struct McpServerStatusSnapshot {
    pub server_infos: HashMap<String, McpServerInfo>,
    pub tools_by_server: HashMap<String, HashMap<String, Tool>>,
    pub resources: HashMap<String, Vec<Resource>>,
    pub resource_templates: HashMap<String, Vec<ResourceTemplate>>,
    pub tool_errors: Vec<McpServerCollectionError>,
    pub resource_errors: Vec<McpServerCollectionError>,
    pub auth_statuses: HashMap<String, McpAuthStatus>,
    pub auth_errors: HashMap<String, &'static str>,
    /// Selected servers in lexicographic order, including unavailable servers.
    pub server_names: Vec<String>,
}

pub async fn collect_mcp_server_status_snapshot_with_detail(
    config: &McpConfig,
    auth: Option<&CodexAuth>,
    submit_id: String,
    runtime_context: McpRuntimeContext,
    codex_apps_tools_cache: CodexAppsToolsCache,
    detail: McpSnapshotDetail,
) -> McpServerStatusSnapshot {
    collect_mcp_server_status_snapshot_impl(
        config,
        auth,
        submit_id,
        runtime_context,
        codex_apps_tools_cache,
        detail,
        None,
        None,
    )
    .await
}

pub async fn collect_mcp_server_status_snapshot_for_servers_with_detail(
    config: &McpConfig,
    auth: Option<&CodexAuth>,
    submit_id: String,
    runtime_context: McpRuntimeContext,
    codex_apps_tools_cache: CodexAppsToolsCache,
    detail: McpSnapshotDetail,
    selected_server_names: &[String],
) -> McpServerStatusSnapshot {
    collect_mcp_server_status_snapshot_impl(
        config,
        auth,
        submit_id,
        runtime_context,
        codex_apps_tools_cache,
        detail,
        Some(selected_server_names),
        None,
    )
    .await
}

async fn collect_mcp_server_status_snapshot_impl(
    config: &McpConfig,
    auth: Option<&CodexAuth>,
    submit_id: String,
    runtime_context: McpRuntimeContext,
    codex_apps_tools_cache: CodexAppsToolsCache,
    detail: McpSnapshotDetail,
    selected_server_names: Option<&[String]>,
    reuse: Option<(&McpStatusSessionCache, McpStatusSessionRequest)>,
) -> McpServerStatusSnapshot {
    let mcp_servers = match selected_server_names {
        Some(names) => effective_selected_mcp_servers(config, auth, names.iter().map(String::as_str)),
        None => effective_mcp_servers(config, auth),
    };
    let mut slot = None;
    let mut warm_listing_error = None;
    let mut reuse_context = None;
    if let Some((cache, request)) = reuse {
        if let Ok(mut locked) = cache.slot.try_lock() {
            let retained = locked.take();
            let key = status_session::eligible_status_key(config, &mcp_servers, &request).await;
            let retained = match retained {
                Some(retained) if retained.matches(key.as_ref(), &request)
                    && retained.manager.status_scope_matches(
                        &retained.key.server, config, &runtime_context,
                    ) =>
                {
                    // A stale pipe can look healthy until its first write.
                    // Do the required tool discovery before starting the other
                    // servers, so a cold replacement never replays their work.
                    match retained.manager.refresh_status_tools(&retained.key.server).await {
                        Ok(()) => Some(retained),
                        Err(StatusCatalogRefreshError::Disconnected) => {
                            retained.manager.shutdown().await;
                            None
                        }
                        Err(StatusCatalogRefreshError::Listing(error)) => {
                            warm_listing_error = Some(error);
                            Some(retained)
                        }
                    }
                }
                Some(retained) => {
                    retained.manager.shutdown().await;
                    None
                }
                None => None,
            };
            slot = Some(locked);
            reuse_context = key.map(|key| (cache, request, key, retained));
        }
    }
    if mcp_servers.is_empty() {
        return McpServerStatusSnapshot {
            server_infos: HashMap::new(),
            tools_by_server: HashMap::new(),
            resources: HashMap::new(),
            resource_templates: HashMap::new(),
            tool_errors: Vec::new(),
            resource_errors: Vec::new(),
            auth_statuses: HashMap::new(),
            auth_errors: HashMap::new(),
            server_names: Vec::new(),
        };
    }

    let auth_checks: HashMap<_, _> = mcp_servers
        .iter()
        .map(|(name, server)| {
            let check = auth::auth_status_check(
                name,
                server,
                &config.codex_home,
                config.mcp_oauth_credentials_store_mode,
                config.auth_keyring_backend_kind,
                auth,
                &runtime_context,
                /*discover*/ true,
            )
            .shared();
            (name.clone(), check)
        })
        .collect();

    let mut server_names: Vec<_> = mcp_servers.keys().cloned().collect();
    server_names.sort_unstable();

    let (tx_event, rx_event) = unbounded();
    drop(rx_event);

    let cancel_token = CancellationToken::new();
    let cancel_on_exit = cancel_token.clone().drop_guard();
    let previous = reuse_context.as_ref().and_then(|(_, _, _, retained)| retained.as_ref());
    let mut mcp_connection_manager = McpConnectionManager::new_with_tool_discovery(
        &mcp_servers,
        config.mcp_oauth_credentials_store_mode,
        config.auth_keyring_backend_kind,
        HashMap::new(),
        &config.approval_policy,
        submit_id,
        tx_event,
        cancel_token.clone(),
        PermissionProfile::default(),
        runtime_context,
        config.codex_home.clone(),
        codex_apps_tools_cache,
        config.codex_apps_tools_cache_key(auth),
        config.prefix_mcp_tool_names,
        config.client_elicitation_capability.clone(),
        /*supports_openai_form_elicitation*/ false,
        ToolPluginProvenance::for_servers(config, Some(&mcp_servers)),
        auth,
        /*codex_apps_auth_manager*/ None,
        /*elicitation_lifecycle*/ None,
        crate::elicitation::ElicitationRequestRouter::default(),
        previous.map(|entry| &entry.manager),
        /*discover_tools*/ true,
        Some(&auth_checks),
    )
    .await;
    let reused = previous.filter(|entry| {
        mcp_connection_manager.shares_status_client(&entry.manager, &entry.key.server)
    });
    let warm_server = reused.map(|entry| entry.key.server.as_str());

    // Startup and its readiness wait follow the credential observation for
    // this server only. The same observation supplies the published status.
    let server_observations = futures::future::join_all(mcp_servers.keys().map(|name| {
        let check = auth_checks[name].clone();
        let manager = &mcp_connection_manager;
        let warm_error = warm_listing_error.as_ref();
        async move {
            let entry = check.await;
            let error = if warm_server == Some(name.as_str()) {
                warm_error.cloned()
            } else {
                manager.wait_for_status_tool_catalog(name).await.err()
            };
            (entry.map(|entry| (name.clone(), entry)), error)
        }
    }));
    // Resource operations start independently and already wait per server.
    // Keep the tool view after its own readiness observations.
    let (server_observations, resources, resource_templates) = tokio::join!(
        server_observations,
        async {
            if detail.include_resources() {
                mcp_connection_manager.list_all_resources(|_| true).await
            } else {
                crate::McpServerCollection::default()
            }
        },
        async {
            if detail.include_resources() {
                mcp_connection_manager.list_all_resource_templates(|_| true).await
            } else {
                crate::McpServerCollection::default()
            }
        },
    );
    let (auth_status_entries, tool_errors): (Vec<_>, Vec<_>) = server_observations.into_iter().unzip();
    let warm_listing_failed = warm_server.is_some_and(|server| {
        tool_errors.iter().flatten().any(|error| error.server == server)
    });
    let mut snapshot = collect_mcp_server_status_snapshot_from_manager(
        &mcp_connection_manager,
        auth_status_entries.into_iter().flatten().collect(),
        server_names,
        resources,
        resource_templates,
        tool_errors.into_iter().flatten().collect(),
    )
    .await;

    if let Some(warm_server) = warm_server.filter(|_| warm_listing_failed) {
        // A failed fresh discovery must not publish metadata or inventories
        // from the older negotiated session.
        snapshot.server_infos.remove(warm_server);
        snapshot.tools_by_server.remove(warm_server);
        snapshot.resources.remove(warm_server);
        snapshot.resource_templates.remove(warm_server);
    }
    let shared_client = reused.is_some();
    if let Some((cache, request, key, previous)) = reuse_context {
        let server = &key.server;
        let valid = snapshot.server_infos.contains_key(server)
            && !snapshot.tool_errors.iter().any(|error| error.server == *server)
            && !snapshot.resource_errors.iter().any(|error| error.server == *server)
            && request.is_current()
            && mcp_connection_manager.can_retain_status_client(server).await;
        if valid {
            // Retain one client, never the HTTP/plugin siblings selected on the same page.
            mcp_connection_manager.retain_status_client(server);
            let retained_until = if shared_client {
                previous.as_ref().map(|entry| entry.max_age)
            } else {
                None
            };
            let startup_guard = if shared_client {
                // The reused client is a child of the original startup token.
                previous.expect("shared client has a previous owner").startup_guard
            } else {
                cancel_on_exit
            };
            if let Some(ref mut slot) = slot {
                cache.publish(slot, key, mcp_connection_manager, startup_guard, request, retained_until);
                return snapshot;
            }
        }
    }
    // A borrowed client must also be retired on a mid-request error.
    cancel_token.cancel();
    snapshot
}

/// The Responses API requires tool names to match `^[a-zA-Z0-9_-]+$`.
/// MCP server/tool names are user-controlled, so sanitize the fully-qualified
/// name we expose to the model by replacing any disallowed character with `_`.
pub(crate) fn sanitize_responses_api_tool_name(name: &str) -> String {
    let mut sanitized = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
            sanitized.push(c);
        } else {
            sanitized.push('_');
        }
    }

    if sanitized.is_empty() {
        "_".to_string()
    } else {
        sanitized
    }
}

fn codex_apps_mcp_bearer_token_env_var() -> Option<String> {
    match env::var(CODEX_CONNECTORS_TOKEN_ENV_VAR) {
        Ok(value) if !value.trim().is_empty() => Some(CODEX_CONNECTORS_TOKEN_ENV_VAR.to_string()),
        Ok(_) => None,
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => Some(CODEX_CONNECTORS_TOKEN_ENV_VAR.to_string()),
    }
}

/// Recognize backend route components in the path, not partial components
/// or matches in the authority, query, or fragment.
fn hosted_mcp_endpoint(base_url: &str, backend_path: &str, public_path: &str) -> String {
    let base_url = canonicalize_chatgpt_base_url(base_url);
    let parsed = url::Url::parse(&base_url);
    let path = parsed.as_ref().map_or("", url::Url::path);
    let segments = path.split('/').collect::<Vec<_>>();
    let suffix = if segments.contains(&"backend-api") {
        backend_path.to_owned()
    } else if segments.windows(2).any(|pair| pair == ["api", "codex"]) {
        public_path.to_owned()
    } else {
        format!("api/codex/{public_path}")
    };
    match parsed {
        Ok(url) => {
            let end = url::Position::AfterPath;
            format!("{}/{suffix}{}", url[..end].trim_end_matches('/'), &url[end..])
        }
        Err(_) => format!("{base_url}/{suffix}"),
    }
}

pub(crate) fn codex_apps_mcp_url_for_base_url(base_url: &str) -> String {
    hosted_mcp_endpoint(base_url, "wham/apps", "apps")
}

pub fn codex_apps_mcp_server_config(
    chatgpt_base_url: &str,
    apps_mcp_product_sku: Option<&str>,
    originator: Option<&str>,
) -> McpServerConfig {
    mcp_server_config_for_url(
        codex_apps_mcp_url_for_base_url(chatgpt_base_url),
        apps_mcp_product_sku,
        originator,
        McpServerAuth::ChatGpt,
    )
}

/// Builds the ChatGPT-hosted plugin runtime served by plugin-service.
pub fn hosted_plugin_runtime_mcp_server_config(
    chatgpt_base_url: &str,
    apps_mcp_product_sku: Option<&str>,
    originator: Option<&str>,
) -> McpServerConfig {
    mcp_server_config_for_url(
        hosted_mcp_endpoint(chatgpt_base_url, "ps/mcp", "ps/mcp"),
        apps_mcp_product_sku,
        originator,
        McpServerAuth::ChatGpt,
    )
}

fn mcp_server_config_for_url(
    url: String,
    apps_mcp_product_sku: Option<&str>,
    originator: Option<&str>,
    auth_mode: McpServerAuth,
) -> McpServerConfig {
    let product_sku = apps_mcp_product_sku.unwrap_or(DEFAULT_CODEX_APPS_MCP_PRODUCT_SKU);
    let mut http_headers =
        HashMap::from([("X-OpenAI-Product-Sku".to_string(), product_sku.to_string())]);
    if let Some(originator) = originator {
        http_headers.insert("originator".to_string(), originator.to_string());
    }

    McpServerConfig {
        transport: McpServerTransportConfig::StreamableHttp {
            url,
            bearer_token_env_var: codex_apps_mcp_bearer_token_env_var(),
            http_headers: Some(http_headers),
            env_http_headers: None,
        },
        auth: auth_mode,
        environment_id: codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID.to_string(),
        enabled: true,
        required: false,
        supports_parallel_tool_calls: false,
        disabled_reason: None,
        startup_timeout_sec: Some(Duration::from_secs(30)),
        tool_timeout_sec: None,
        default_tools_approval_mode: None,
        enabled_tools: None,
        disabled_tools: None,
        scopes: None,
        oauth: None,
        oauth_resource: None,
        tools: HashMap::new(),
    }
}

fn protocol_tool_from_rmcp_tool(
    tool: &rmcp::model::Tool,
) -> Result<Tool, (&'static str, serde_json::Error)> {
    let tool = Tool {
        name: tool.name.to_string(),
        title: tool.title.clone(),
        description: tool.description.as_deref().map(str::to_owned),
        input_schema: serde_json::Value::Object(tool.input_schema.as_ref().clone()),
        output_schema: tool.output_schema.as_deref().cloned().map(serde_json::Value::Object),
        annotations: convert_mcp_optional(&tool.annotations).map_err(|err| ("serialize", err))?,
        icons: convert_mcp_icons(&tool.icons).map_err(|err| ("serialize", err))?,
        meta: convert_mcp_optional(&tool.meta).map_err(|err| ("serialize", err))?,
    };
    tool.validate_mcp().map_err(|err| ("convert", err))?;
    Ok(tool)
}

fn convert_mcp_optional<T: serde::Serialize>(
    value: &Option<T>,
) -> Result<Option<serde_json::Value>, serde_json::Error> {
    value.as_ref().map(serde_json::to_value).transpose()
}

fn convert_mcp_icons(
    icons: &Option<Vec<rmcp::model::Icon>>,
) -> Result<Option<Vec<serde_json::Value>>, serde_json::Error> {
    icons.as_ref().map(|icons| icons.iter().map(serde_json::to_value).collect()).transpose()
}

fn protocol_template_from_rmcp(
    template: rmcp::model::ResourceTemplate,
) -> Result<ResourceTemplate, serde_json::Error> {
    let template = ResourceTemplate {
        annotations: convert_mcp_optional(&template.annotations)?,
        uri_template: template.uri_template,
        name: template.name,
        title: template.title,
        description: template.description,
        mime_type: template.mime_type,
        icons: convert_mcp_icons(&template.icons)?,
        meta: convert_mcp_optional(&template.meta)?,
    };
    template.validate_mcp()?;
    Ok(template)
}

fn auth_statuses_from_entries(
    auth_status_entries: &HashMap<String, crate::mcp::auth::McpAuthStatusEntry>,
) -> HashMap<String, McpAuthStatus> {
    auth_status_entries
        .iter()
        .map(|(name, entry)| (name.clone(), McpAuthStatus::from(entry.auth_state)))
        .collect::<HashMap<_, _>>()
}

fn convert_mcp_resources(
    resources: HashMap<String, Vec<rmcp::model::Resource>>,
    errors: &mut Vec<McpServerCollectionError>,
) -> HashMap<String, Vec<Resource>> {
    resources
        .into_iter()
        .map(|(name, resources)| {
            let resources = resources
                .into_iter()
                .filter_map(|resource| {
                    let uri = resource.uri.clone();
                    match crate::resource_client::resource_from_rmcp(resource) {
                        Ok(resource) => Some(resource),
                        Err(err) => {
                            tracing::warn!(server = %name, uri = %uri, "Failed to convert MCP resource: {err}");
                            errors.push(McpServerCollectionError::new(
                                name.clone(),
                                format!("Failed to convert MCP resource {uri:?}"),
                            ));
                            None
                        }
                    }
                })
                .collect::<Vec<_>>();
            (name, resources)
        })
        .collect::<HashMap<_, _>>()
}

fn convert_mcp_resource_templates(
    resource_templates: HashMap<String, Vec<rmcp::model::ResourceTemplate>>,
    errors: &mut Vec<McpServerCollectionError>,
) -> HashMap<String, Vec<ResourceTemplate>> {
    resource_templates
        .into_iter()
        .map(|(name, templates)| {
            let templates = templates
                .into_iter()
                .filter_map(|template| {
                    let uri_template = template.uri_template.clone();
                    let template_name = template.name.clone();
                    let converted = protocol_template_from_rmcp(template);
                    match converted {
                        Ok(template) => Some(template),
                        Err(err) => {
                            tracing::warn!(server = %name, "Failed to convert MCP resource template (uri_template={uri_template:?}, name={template_name:?}): {err}");
                            errors.push(McpServerCollectionError::new(
                                name.clone(),
                                format!("Failed to convert MCP resource template {template_name:?} ({uri_template:?})"),
                            ));
                            None
                        }
                    }
                })
                .collect::<Vec<_>>();
            (name, templates)
        })
        .collect::<HashMap<_, _>>()
}

async fn collect_mcp_server_status_snapshot_from_manager(
    mcp_connection_manager: &McpConnectionManager,
    auth_status_entries: HashMap<String, crate::mcp::auth::McpAuthStatusEntry>,
    server_names: Vec<String>,
    resources: crate::McpServerCollection<rmcp::model::ListResourcesResult>,
    resource_templates: crate::McpServerCollection<rmcp::model::ListResourceTemplatesResult>,
    mut tool_errors: Vec<McpServerCollectionError>,
) -> McpServerStatusSnapshot {
    let (tools, server_infos) = tokio::join!(
        mcp_connection_manager.list_all_tools_snapshot(),
        mcp_connection_manager.list_available_server_infos(),
    );

    let mut tools_by_server = HashMap::<String, HashMap<String, Tool>>::new();
    for tool_info in tools.iter() {
        let tool = match protocol_tool_from_rmcp_tool(&tool_info.tool) {
            Ok(tool) => tool,
            Err((stage, err)) => {
                let name = &tool_info.tool.name;
                tracing::warn!(server = %tool_info.server_name, "Failed to {stage} MCP tool {name:?}: {err}");
                tool_errors.push(McpServerCollectionError::new(
                    tool_info.server_name.clone(),
                    format!("Failed to {stage} MCP tool {name:?}"),
                ));
                continue;
            }
        };
        let tool_name = tool.name.clone();
        tools_by_server
            .entry(tool_info.server_name.clone())
            .or_default()
            .insert(tool_name, tool);
    }

    let mut resource_errors: Vec<_> = resources.errors.into_iter().chain(resource_templates.errors).collect();
    McpServerStatusSnapshot {
        server_infos,
        tools_by_server,
        tool_errors,
        resources: convert_mcp_resources(
            resources
                .results
                .into_iter()
                .map(|(server, page)| (server, page.resources))
                .collect(),
            &mut resource_errors,
        ),
        resource_templates: convert_mcp_resource_templates(
            resource_templates
                .results
                .into_iter()
                .map(|(server, page)| (server, page.resource_templates))
                .collect(),
            &mut resource_errors,
        ),
        resource_errors,
        auth_statuses: auth_statuses_from_entries(&auth_status_entries),
        auth_errors: auth_status_entries
            .into_iter()
            .filter_map(|(name, entry)| entry.auth_error().map(|error| (name, error)))
            .collect(),
        server_names,
    }
}

