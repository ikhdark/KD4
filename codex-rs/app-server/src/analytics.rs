//! Analytics setup shared by the standalone and embedded processors.

use std::sync::Arc;

use crate::AppServerTransport;
use codex_analytics::AppServerRpcTransport;
use codex_analytics::AnalyticsEventsClient;
use codex_core::config::Config;
use codex_login::AuthManager;

pub(super) fn analytics_rpc_transport(transport: &AppServerTransport) -> AppServerRpcTransport {
    match transport {
        AppServerTransport::Stdio => AppServerRpcTransport::Stdio,
        AppServerTransport::UnixSocket { .. }
        | AppServerTransport::WebSocket { .. }
        | AppServerTransport::Off => AppServerRpcTransport::Websocket,
    }
}

pub(crate) fn analytics_events_client_from_config(
    auth_manager: Arc<AuthManager>,
    config: &Config,
) -> AnalyticsEventsClient {
    AnalyticsEventsClient::new(
        auth_manager,
        config.chatgpt_base_url.clone(),
        Some(app_server_analytics_enabled(config.analytics_enabled)),
        config.http_client_factory(),
    )
}

fn app_server_analytics_enabled(configured: Option<bool>) -> bool {
    configured.unwrap_or(false)
}

