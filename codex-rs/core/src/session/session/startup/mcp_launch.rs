//! Owns launching the MCP runtime of a starting session.

use std::collections::HashMap;
use std::sync::Arc;

use async_channel::Sender;
use codex_config::McpServerConfig;
use codex_exec_server::EnvironmentManager;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionDataInit;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_mcp::McpConnectionManager;
use codex_mcp::McpRuntimeContext;
use codex_mcp::StartupElicitationRoute;
use codex_mcp::ToolPluginProvenance;
use codex_protocol::protocol::Event;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::info_span;

use super::super::LOG_TARGET;
use crate::config::Config;
use crate::mcp::McpManager;
use crate::mcp::McpRuntimeProjection;
use crate::session::INITIAL_SUBMIT_ID;
use crate::session::session::Session;
use crate::session::session::SessionConfiguration;

/// What the launch needs to know before the session exists.
pub(super) struct McpLaunch {
    mcp_projection: McpRuntimeProjection,
    pub(super) mcp_servers: HashMap<String, McpServerConfig>,
    tool_plugin_provenance: ToolPluginProvenance,
}

pub(super) fn mcp_runtime_context(
    environment_manager: &Arc<EnvironmentManager>,
    session_configuration: &SessionConfiguration,
) -> McpRuntimeContext {
    let mcp_runtime_cwd = session_configuration.cwd().to_path_buf();
    // Spawned agents cannot call MCP tools (DynamicExternal), so they start
    // optional local stdio servers on first use when an identical server's
    // catalog is already known in this process.
    McpRuntimeContext::new(Arc::clone(environment_manager), mcp_runtime_cwd)
        .with_deferred_optional_stdio_startup(matches!(
            session_configuration.session_source,
            codex_protocol::protocol::SessionSource::SubAgent(_)
        ))
}

pub(super) async fn load_auth_and_mcp(
    auth_manager: &AuthManager,
    mcp_manager: &McpManager,
    config: &Config,
    mcp_thread_init: &ExtensionDataInit,
    thread_extension_data: &ExtensionData,
    mcp_originator: &str,
) -> (Option<CodexAuth>, McpLaunch) {
    let (auth, mcp_projection) = tokio::join!(
        auth_manager.auth(),
        mcp_manager.runtime_config_for_step(
            config,
            mcp_thread_init,
            thread_extension_data,
            mcp_originator,
        ),
    );
    let mcp_config = &mcp_projection.config;
    let mcp_servers = codex_mcp::configured_mcp_servers(mcp_config);
    let tool_plugin_provenance = codex_mcp::tool_plugin_provenance(mcp_config);
    (auth, McpLaunch { mcp_projection, mcp_servers, tool_plugin_provenance })
}

impl McpLaunch {
    /// Connects the servers and installs their manager. The caller keeps the returned
    /// route for the rest of the startup: it owns the elicitations of that phase.
    pub(super) async fn install(
        self,
        sess: &Arc<Session>,
        tx_event: &Sender<Event>,
        session_configuration: &SessionConfiguration,
        mcp_runtime_context: McpRuntimeContext,
    ) -> anyhow::Result<StartupElicitationRoute> {
        let Self {
            mcp_projection,
            mcp_servers,
            tool_plugin_provenance,
        } = self;
        let mcp_startup_cancellation_token = {
            let mut cancel_guard = sess.services.mcp_startup_cancellation_token.lock().await;
            cancel_guard.cancel();
            let cancel_token = CancellationToken::new();
            *cancel_guard = cancel_token.clone();
            cancel_token
        };
        let startup_route =
            codex_mcp::ElicitationRequestRouter::default().startup_route(sess.thread_id);
        let mcp_connection_manager = McpConnectionManager::new(
            &mcp_servers,
            &session_configuration.approval_policy,
            codex_mcp::McpStartupOrigin::from(INITIAL_SUBMIT_ID.to_owned())
                .with_diagnostics(sess.mcp_diagnostics()),
            tx_event.clone(),
            mcp_startup_cancellation_token,
            session_configuration.permission_profile(),
            mcp_runtime_context.clone(),
            /*prefix_mcp_tool_names*/ true,
            mcp_projection.config.client_elicitation_capability.clone(),
            sess.services
                .supports_openai_form_elicitation
                .load(std::sync::atomic::Ordering::Relaxed),
            tool_plugin_provenance.with_workspace_access(sess.services.plugins_manager.workspace_access()),
            Some(sess.mcp_elicitation_lifecycle()),
            startup_route.router(),
            /*previous_manager*/ None,
        )
        .instrument(info_span!(
            target: LOG_TARGET, "session_init.mcp_manager_init",
            otel.name = "session_init.mcp_manager_init",
        ))
        .await;
        sess.services
            .install_mcp_connection_manager(
                Arc::new(mcp_projection.config),
                mcp_projection.plugins_available,
                mcp_runtime_context,
                mcp_connection_manager,
            )
            .await?;
        Ok(startup_route)
    }
}
