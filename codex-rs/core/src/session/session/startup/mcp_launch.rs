//! Owns launching the MCP runtime of a starting session.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_config::McpServerConfig;
use codex_config::McpToolSurface;
use codex_exec_server::EnvironmentManager;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_mcp::McpRuntimeContext;
use codex_mcp::StartupElicitationRoute;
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
) -> (Option<CodexAuth>, McpLaunch) {
    let (auth, mcp_projection) = tokio::join!(
        auth_manager.auth(),
        mcp_manager.runtime_projection(config),
    );
    let mcp_config = &mcp_projection.config;
    let mcp_servers = codex_mcp::configured_mcp_servers(mcp_config);
    (auth, McpLaunch { mcp_projection, mcp_servers })
}

const HIDDEN_TOOLS: &str =
    "These MCP servers keep their tools from Code Mode, the only place where KD4 offers external tools, so the model sees none of them";

/// What the process has already said. Every thread starts the same servers.
static HIDDEN_TOOLS_TOLD: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

impl McpLaunch {
    /// Names the enabled servers that the model cannot use, the first time that one starts.
    pub(super) fn hidden_tools_warning(&self) -> Option<String> {
        let mut told = HIDDEN_TOOLS_TOLD.lock().unwrap_or_else(PoisonError::into_inner);
        let mut names = self
            .mcp_servers
            .iter()
            .filter(|(_, server)| {
                server.enabled && server.omit_tools_from.contains(&McpToolSurface::CodeMode)
            })
            .map(|(name, _)| name.clone())
            .filter(|name| told.insert(name.clone()))
            .collect::<Vec<_>>();
        names.sort_unstable();
        (!names.is_empty()).then(|| format!("{HIDDEN_TOOLS}: {}.", names.join(", ")))
    }

    /// Connects the servers and installs their manager. The caller keeps the returned
    /// route for the rest of the startup: it owns the elicitations of that phase.
    pub(super) async fn install(
        self,
        sess: &Arc<Session>,
        session_configuration: &SessionConfiguration,
        mcp_runtime_context: McpRuntimeContext,
    ) -> anyhow::Result<StartupElicitationRoute> {
        let Self {
            mcp_projection,
            mcp_servers,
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
        let mcp_connection_manager = sess.connect_mcp_servers(
            &mcp_servers,
            &mcp_projection.config,
            &session_configuration.approval_policy,
            codex_mcp::McpStartupOrigin::from(INITIAL_SUBMIT_ID.to_owned()),
            mcp_startup_cancellation_token,
            mcp_runtime_context.clone(),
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
