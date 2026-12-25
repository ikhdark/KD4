//! Owns remembering that a user does not want a suggestion again.

use codex_config::ConfigEdit;
use codex_config::ConfigEditsBuilder;
use codex_config::types::ToolSuggestDisabledTool;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use codex_rmcp_client::ElicitationAction;
use codex_rmcp_client::ElicitationResponse;
use codex_tools::DiscoverablePluginInfo;
use codex_tools::REQUEST_PLUGIN_INSTALL_PERSIST_ALWAYS_VALUE;
use codex_tools::REQUEST_PLUGIN_INSTALL_PERSIST_KEY;
use serde_json::Value;
use tracing::warn;

fn suggestion_preference_not_saved(name: impl std::fmt::Display) -> String {
    format!(
        "Could not save the do-not-suggest-again preference for {name}. This suggestion may appear again in a future turn."
    )
}

async fn maybe_persist_disabled_install_request(
    codex_home: &codex_utils_absolute_path::AbsolutePathBuf,
    tool: &DiscoverablePluginInfo,
    response: &ElicitationResponse,
) -> anyhow::Result<bool> {
    if !request_plugin_install_response_requests_persistent_disable(response) {
        return Ok(false);
    }

    persist_disabled_install_request(codex_home, tool).await?;
    Ok(true)
}

pub(super) async fn handle_disabled_install_persistence(
    session: &crate::session::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    codex_home: &codex_utils_absolute_path::AbsolutePathBuf,
    tool: &DiscoverablePluginInfo,
    response: &ElicitationResponse,
) {
    match maybe_persist_disabled_install_request(codex_home, tool, response).await {
        Ok(true) => session.reload_user_config_layer().await,
        Ok(false) => {}
        Err(err) => {
            warn!(
                target: super::LOG_TARGET, error = %err,
                tool_id = tool.id(),
                "failed to persist disabled tool suggestion"
            );
            session
                .send_event(
                    turn,
                    EventMsg::Warning(WarningEvent {
                        message: suggestion_preference_not_saved(tool.name()),
                    }),
                )
                .await;
        }
    }
}

fn request_plugin_install_response_requests_persistent_disable(
    response: &ElicitationResponse,
) -> bool {
    if response.action != ElicitationAction::Decline {
        return false;
    }

    response
        .meta
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|meta| meta.get(REQUEST_PLUGIN_INSTALL_PERSIST_KEY))
        .and_then(Value::as_str)
        == Some(REQUEST_PLUGIN_INSTALL_PERSIST_ALWAYS_VALUE)
}

async fn persist_disabled_install_request(
    codex_home: &codex_utils_absolute_path::AbsolutePathBuf,
    tool: &DiscoverablePluginInfo,
) -> anyhow::Result<()> {
    ConfigEditsBuilder::new(codex_home)
        .with_edits([ConfigEdit::AddToolSuggestDisabledTool(
            disabled_install_request(tool),
        )])
        .apply()
        .await
}

fn disabled_install_request(tool: &DiscoverablePluginInfo) -> ToolSuggestDisabledTool {
    ToolSuggestDisabledTool::plugin(tool.id())
}
