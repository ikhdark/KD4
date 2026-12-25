//! Owns confirming that an accepted plugin is installed with its servers ready.

use std::sync::Arc;
use std::time::Duration;

use codex_core_plugins::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use codex_core_plugins::remote::RemoteMarketplace;
use codex_tools::DiscoverablePluginInfo;
use tracing::warn;

const PLUGIN_MCP_READY_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) async fn verify_request_plugin_install_completed(
    session: &Arc<crate::session::session::Session>,
    turn: &crate::session::turn_context::TurnContext,
    tool: &DiscoverablePluginInfo,
    auth: Option<&codex_login::CodexAuth>,
) -> anyhow::Result<bool> {
    if is_remote_plugin_install_suggestion(&tool.id) {
        let remote_marketplaces = refresh_remote_installed_plugins_cache_after_install(
            session,
            turn,
            auth,
            tool.id.as_str(),
        )
        .await?;
        return Ok(verified_remote_plugin_install_completed(
            &remote_marketplaces,
            tool.id.as_str(),
            tool.remote_plugin_id.as_deref(),
        ));
    }

    session.reload_user_config_layer().await;
    let config = session.get_config().await;
    let plugin_installed = verified_plugin_install_completed(
        tool.id.as_str(),
        config.as_ref(),
        Arc::clone(&session.services.plugins_manager),
    )
    .await;
    let mcp_servers_completed = if matches!(&plugin_installed, Ok(true)) {
        refresh_requested_mcp_servers_after_install(
            session,
            turn,
            config.as_ref(),
            &tool.mcp_server_names,
            tool.id.as_str(),
        )
        .await
    } else {
        false
    };
    Ok(plugin_installed? && mcp_servers_completed)
}

async fn refresh_remote_installed_plugins_cache_after_install(
    session: &crate::session::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    auth: Option<&codex_login::CodexAuth>,
    tool_id: &str,
) -> anyhow::Result<Vec<RemoteMarketplace>> {
    let plugins_manager = &session.services.plugins_manager;
    let plugins_config = turn.config.plugins_config_input();
    let outcome = plugins_manager
        .build_and_cache_remote_installed_plugin_marketplaces(
            &plugins_config,
            auth,
            &[REMOTE_GLOBAL_MARKETPLACE_NAME],
            /*on_effective_plugins_changed*/ None,
        )
        .await
        .map_err(|err| anyhow::anyhow!("remote installed-plugin refresh for {tool_id}: {err:#}"))?;
    if let Some(failure) = outcome
        .failures
        .iter()
        .find(|failure| failure.marketplace_names.contains(&REMOTE_GLOBAL_MARKETPLACE_NAME))
    {
        anyhow::bail!("remote installed-plugin refresh for {tool_id}: {}", failure.error);
    }
    Ok(outcome.marketplaces)
}

fn verified_remote_plugin_install_completed(
    remote_marketplaces: &[RemoteMarketplace],
    requested_config_id: &str,
    requested_remote_plugin_id: Option<&str>,
) -> bool {
    remote_marketplaces
        .iter()
        .flat_map(|marketplace| marketplace.plugins.iter())
        .any(|plugin| {
            plugin.installed
                && match requested_remote_plugin_id {
                    Some(id) => plugin.remote_plugin_id == id,
                    None => plugin.id == requested_config_id,
                }
        })
}

async fn refresh_requested_mcp_servers_after_install(
    session: &Arc<crate::session::session::Session>,
    turn: &crate::session::turn_context::TurnContext,
    config: &crate::config::Config,
    expected_mcp_server_names: &[String],
    tool_id: &str,
) -> bool {
    if expected_mcp_server_names.is_empty() {
        return true;
    }

    session.refresh_mcp_servers_now(turn, config).await;
    let runtime = session.services.latest_mcp_runtime();
    let manager = runtime.manager();
    let ready = tokio::time::timeout(PLUGIN_MCP_READY_TIMEOUT, async {
        for server_name in expected_mcp_server_names {
            let Some(server) = runtime.config().mcp_server_catalog.server(server_name) else {
                return false;
            };
            if !server.config().enabled
                || !matches!(server.source(), codex_mcp::McpServerSource::Plugin(owner)
                    if owner.plugin_id() == tool_id)
            {
                return false;
            }
            if !manager
                .wait_for_server_ready(server_name, PLUGIN_MCP_READY_TIMEOUT)
                .await
            {
                return false;
            }
        }
        true
    })
    .await
    .unwrap_or(false);
    if !ready {
        warn!(
            target: super::LOG_TARGET, "installed plugin {tool_id} did not expose every requested MCP server before the readiness timeout"
        );
    }
    ready
}

fn is_remote_plugin_install_suggestion(plugin_id: &str) -> bool {
    plugin_id
        .rsplit_once('@')
        .is_some_and(|(_, marketplace_name)| marketplace_name == REMOTE_GLOBAL_MARKETPLACE_NAME)
}

async fn verified_plugin_install_completed(
    tool_id: &str,
    config: &crate::config::Config,
    plugins_manager: Arc<codex_core_plugins::PluginsManager>,
) -> anyhow::Result<bool> {
    let plugins_input = config.plugins_config_input();
    let tool_id = tool_id.to_string();
    tokio::task::spawn_blocking(move || {
        let outcome = plugins_manager.list_marketplaces_for_config(
            &plugins_input,
            &[],
            /*include_openai_curated*/ true,
        )?;
        let installed = outcome
            .marketplaces
            .into_iter()
            .flat_map(|marketplace| marketplace.plugins)
            .any(|plugin| plugin.id == tool_id && plugin.installed);
        // An installed match is conclusive even if a sibling marketplace could not be read.
        if !installed && !outcome.errors.is_empty() {
            anyhow::bail!("incomplete plugin marketplace listing: {:?}", outcome.errors);
        }
        Ok(installed)
    })
    .await?
}
