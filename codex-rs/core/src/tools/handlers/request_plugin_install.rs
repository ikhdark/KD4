//! Asks the user to install one plugin.

mod candidates;
mod disabled_suggestion;
mod install_verification;
mod spec;

use std::sync::Arc;

use codex_analytics::PluginInstallRequestSource;
use codex_analytics::PluginInstallRequested;
use codex_analytics::PluginInstallRequestedPlugin;
use codex_analytics::build_track_events_context;
use codex_rmcp_client::ElicitationAction;
use codex_tools::DiscoverablePluginInfo;
use codex_tools::REQUEST_PLUGIN_INSTALL_TOOL_NAME;
use codex_tools::RequestPluginInstallArgs;
use codex_tools::RequestPluginInstallResult;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_tools::build_request_plugin_install_elicitation_request;
use codex_tools::filter_request_plugin_install_discoverable_tools_for_client;
use rmcp::model::RequestId;
use serde::Deserialize;
use serde::Serialize;
use tracing::warn;

use crate::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
pub(crate) use candidates::discover_plugin_install_candidates;
use disabled_suggestion::handle_disabled_install_persistence;
use install_verification::verify_request_plugin_install_completed;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct RecommendedPluginInstallArgs {
    plugin_id: String,
    suggest_reason: String,
}

#[derive(Serialize)]
struct RequestPluginInstallOutput {
    #[serde(flatten)]
    result: RequestPluginInstallResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    completion_verification_error: Option<&'static str>,
}

pub enum RequestPluginInstallHandler {
    OnDemand,
    Recommended(Vec<DiscoverablePluginInfo>),
}

impl ToolExecutor<ToolInvocation> for RequestPluginInstallHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(REQUEST_PLUGIN_INSTALL_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        spec::create_request_plugin_install_tool(self)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        false
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl RequestPluginInstallHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            payload,
            session,
            step_context,
            call_id,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);

        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::Fatal(format!(
                    "{REQUEST_PLUGIN_INSTALL_TOOL_NAME} handler received unsupported payload"
                )));
            }
        };

        let (requested_tool_id, suggest_reason, source) = match self {
            Self::OnDemand => {
                let args: RequestPluginInstallArgs = parse_arguments(&arguments)?;
                (args.tool_id, args.suggest_reason, PluginInstallRequestSource::LegacyDiscovery)
            }
            Self::Recommended(_) => {
                let args: RecommendedPluginInstallArgs = parse_arguments(&arguments)?;
                (args.plugin_id, args.suggest_reason, PluginInstallRequestSource::EndpointRecommendation)
            }
        };
        let suggest_reason = suggest_reason.trim();
        if suggest_reason.is_empty() {
            return Err(FunctionCallError::RespondToModel(
                "suggest_reason must not be empty".to_string(),
            ));
        }
        if turn.app_server_client_name.as_deref() == Some("codex-tui") {
            return Err(FunctionCallError::RespondToModel(
                "plugin install requests are not available in codex-tui yet".to_string(),
            ));
        }

        if !session.services.plugins_manager.workspace_plugins_enabled().await {
            return Err(FunctionCallError::RespondToModel(
                "plugin install requests are disabled by this workspace".to_string(),
            ));
        }

        let candidates = match self {
            Self::OnDemand => discover_plugin_install_candidates(session.as_ref(), step_context.as_ref()).await?,
            Self::Recommended(tools) => tools.clone(),
        };
        let discoverable_tools = filter_request_plugin_install_discoverable_tools_for_client(
            candidates,
            turn.app_server_client_name.as_deref(),
        );

        let tool = discoverable_tools
            .into_iter()
            .find(|tool| tool.id() == requested_tool_id)
            .ok_or_else(|| {
                FunctionCallError::RespondToModel(self.unknown_plugin_message())
            })?;

        let suggestion_id = format!("request_plugin_install_{call_id}");
        {
            session
                .services
                .analytics_events_client
                .track_plugin_install_requested(
                    build_track_events_context(
                        turn.model_info.slug.clone(),
                        session.thread_id.to_string(),
                        turn.sub_id.clone(),
                        turn.originator.clone(),
                    ),
                    PluginInstallRequested {
                        suggestion_id: suggestion_id.clone(),
                        plugins: vec![PluginInstallRequestedPlugin {
                            plugin_id: tool.id.clone(),
                            remote_plugin_id: tool.remote_plugin_id.clone(),
                            plugin_name: tool.name.clone(),
                            connector_ids: Vec::new(),
                        }],
                        source,
                    },
                );
        }

        let request_id = RequestId::String(suggestion_id.into());
        let request = build_request_plugin_install_elicitation_request(suggest_reason, &tool);
        let elicitation = session
            .request_mcp_server_elicitation(
                turn.as_ref(),
                REQUEST_PLUGIN_INSTALL_TOOL_NAME.to_string(),
                request_id,
                request,
            )
            .await;
        let response = elicitation.response;
        if !elicitation.sent && response.is_none() {
            return Err(FunctionCallError::RespondToModel(
                "Installation request was not sent because its originating turn is no longer active. No user decision was received.".to_string(),
            ));
        }
        if let Some(response) = response.as_ref() {
            handle_disabled_install_persistence(
                &session,
                &turn,
                &turn.config.codex_home,
                &tool,
                response,
            )
            .await;
        }
        let user_confirmed = response
            .as_ref()
            .is_some_and(|response| response.action == ElicitationAction::Accept);

        let (completed, completion_verification_error) = if user_confirmed {
            let auth = session.services.auth_manager.auth().await;
            match verify_request_plugin_install_completed(
                &session,
                &turn,
                &tool,
                auth.as_ref(),
            )
            .await
            {
                Ok(completed) => (completed, None),
                Err(error) => {
                    warn!(
                        error = %error,
                        tool_id = tool.id(),
                        "could not verify installation against the plugin catalog"
                    );
                    (
                        false,
                        Some(
                            "Could not verify installation against the plugin catalog. The user accepted the request, but its outcome is unknown. Do not repeat the installation request based on this result.",
                        ),
                    )
                }
            }
        } else {
            (false, None)
        };

        if elicitation.sent {
            let response_action = match response.as_ref().map(|response| &response.action) {
                Some(ElicitationAction::Accept) => "accept",
                Some(ElicitationAction::Decline) => "decline",
                Some(ElicitationAction::Cancel) => "cancel",
                Some(_) => "unknown",
                None => "unavailable",
            };
            turn.session_telemetry.record_plugin_install_suggestion(
                "plugin",
                tool.id(),
                tool.name(),
                response_action,
                user_confirmed,
                completed,
            );
        }

        let content = serde_json::to_string(&RequestPluginInstallOutput {
            result: RequestPluginInstallResult {
                completed,
                user_confirmed,
                tool_id: tool.id().to_string(),
                tool_name: tool.name().to_string(),
                suggest_reason: suggest_reason.to_string(),
            },
            completion_verification_error,
        })
        .map_err(|err| {
            FunctionCallError::Fatal(format!(
                "failed to serialize {REQUEST_PLUGIN_INSTALL_TOOL_NAME} response: {err}"
            ))
        })?;

        Ok(boxed_tool_output(FunctionToolOutput::from_text(
            content,
            Some(true),
        )))
    }
}

impl CoreToolRuntime for RequestPluginInstallHandler {}
