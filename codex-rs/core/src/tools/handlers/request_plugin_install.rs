pub(crate) mod spec;

use std::sync::Arc;
use std::time::Duration;

use codex_analytics::PluginInstallRequestSource;
use codex_analytics::PluginInstallRequested;
use codex_analytics::PluginInstallRequestedPlugin;
use codex_analytics::build_track_events_context;
use codex_config::types::ToolSuggestDisabledTool;
use codex_core_plugins::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use codex_core_plugins::remote::RemoteMarketplace;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use codex_rmcp_client::ElicitationAction;
use codex_rmcp_client::ElicitationResponse;
use codex_tools::DiscoverablePluginInfo;
use codex_tools::LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME;
use codex_tools::REQUEST_PLUGIN_INSTALL_PERSIST_ALWAYS_VALUE;
use codex_tools::REQUEST_PLUGIN_INSTALL_PERSIST_KEY;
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
use serde_json::Value;
use tracing::warn;

use crate::FunctionCallError;
use crate::config::edit::ConfigEdit;
use crate::config::edit::ConfigEditsBuilder;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::request_plugin_install_spec::create_request_plugin_install_tool;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use crate::tools::router::ToolSuggestPresentation;

const PLUGIN_MCP_READY_TIMEOUT: Duration = Duration::from_secs(10);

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

pub struct RequestPluginInstallHandler {
    discoverable_tools: Vec<DiscoverablePluginInfo>,
    presentation: ToolSuggestPresentation,
    on_demand: bool,
}

impl RequestPluginInstallHandler {
    pub(crate) fn new(
        discoverable_tools: Vec<DiscoverablePluginInfo>,
        presentation: ToolSuggestPresentation,
    ) -> Self {
        Self {
            discoverable_tools,
            presentation,
            on_demand: false,
        }
    }

    pub(crate) fn on_demand() -> Self {
        Self {
            discoverable_tools: Vec::new(),
            presentation: ToolSuggestPresentation::ListTool,
            on_demand: true,
        }
    }
}

impl ToolExecutor<ToolInvocation> for RequestPluginInstallHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(REQUEST_PLUGIN_INSTALL_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_request_plugin_install_tool(self.presentation)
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

        let (requested_tool_id, suggest_reason) = match self.presentation {
            ToolSuggestPresentation::ListTool => {
                let args: RequestPluginInstallArgs = parse_arguments(&arguments)?;
                (args.tool_id, args.suggest_reason)
            }
            ToolSuggestPresentation::RecommendationContext => {
                let args: RecommendedPluginInstallArgs = parse_arguments(&arguments)?;
                (args.plugin_id, args.suggest_reason)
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

        let candidates = if self.on_demand {
            discover_plugin_install_candidates(session.as_ref(), step_context.as_ref()).await?
        } else {
            self.discoverable_tools.clone()
        };
        let discoverable_tools = filter_request_plugin_install_discoverable_tools_for_client(
            candidates,
            turn.app_server_client_name.as_deref(),
        );

        let tool = discoverable_tools
            .into_iter()
            .find(|tool| tool.id() == requested_tool_id)
            .ok_or_else(|| {
                let (argument_name, source) = match self.presentation {
                    ToolSuggestPresentation::ListTool => (
                        "tool_id",
                        format!(
                            "the discoverable tools returned by {LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME}"
                        ),
                    ),
                    ToolSuggestPresentation::RecommendationContext => (
                        "plugin_id",
                        "the entries in the <recommended_plugins> list".to_string(),
                    ),
                };
                FunctionCallError::RespondToModel(format!(
                    "{argument_name} must match one of {source}"
                ))
            })?;

        let suggestion_id = format!("request_plugin_install_{call_id}");
        {
            let source = match self.presentation {
                ToolSuggestPresentation::ListTool => PluginInstallRequestSource::LegacyDiscovery,
                ToolSuggestPresentation::RecommendationContext => {
                    PluginInstallRequestSource::EndpointRecommendation
                }
            };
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

impl CoreToolRuntime for RequestPluginInstallHandler {}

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

async fn handle_disabled_install_persistence(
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
                error = %err,
                tool_id = tool.id(),
                "failed to persist disabled tool suggestion"
            );
            session
                .send_event(
                    turn,
                    EventMsg::Warning(WarningEvent {
                        message: format!(
                            "Could not save the do-not-suggest-again preference for {}. This suggestion may appear again in a future turn.",
                            tool.name()
                        ),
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

async fn verify_request_plugin_install_completed(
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
                && (plugin.id == requested_config_id
                    || requested_remote_plugin_id.is_some_and(|remote_plugin_id| {
                        plugin.remote_plugin_id == remote_plugin_id
                    }))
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
            "installed plugin {tool_id} did not expose every requested MCP server before the readiness timeout"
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

