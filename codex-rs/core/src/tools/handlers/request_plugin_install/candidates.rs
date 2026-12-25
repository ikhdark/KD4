//! Owns which plugins may be suggested in this turn.

use codex_tools::DiscoverablePluginInfo;
use codex_tools::filter_request_plugin_install_discoverable_tools_for_client;

use crate::FunctionCallError;

pub(crate) async fn discover_plugin_install_candidates(
    session: &crate::session::session::Session,
    step: &crate::session::step_context::StepContext,
) -> Result<Vec<DiscoverablePluginInfo>, FunctionCallError> {
    let turn = &step.turn;
    let manager = &session.services.plugins_manager;
    let config = turn.config.plugins_config_input();
    let loaded = manager.plugins_for_config(&config).await;
    let auth = session.services.auth_manager.auth().await;
    if let Some(candidates) = manager
        .recommended_plugin_candidates_for_config(
            codex_core_plugins::RecommendedPluginCandidatesInput {
                plugins_config: &config,
                loaded_plugins: &loaded,
                auth: auth.as_ref(),
                disabled_tools: &turn.config.tool_suggest.disabled_tools,
                app_server_client_name: turn.app_server_client_name.as_deref(),
            },
        )
        .await
    {
        return Ok(candidates);
    }
    crate::plugins::list_tool_suggest_discoverable_plugins(
        &turn.config,
        manager,
        auth.as_ref(),
    )
    .await
    .map(|plugins| {
        filter_request_plugin_install_discoverable_tools_for_client(
            plugins,
            turn.app_server_client_name.as_deref(),
        )
    })
    .map_err(|err| FunctionCallError::RespondToModel(format!("plugin discovery failed: {err}")))
}
