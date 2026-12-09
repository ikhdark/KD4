use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crate::config::Config;
use crate::config::edit::ConfigEdit;
use crate::config::edit::ConfigEditsBuilder;
use crate::hook_runtime::run_permission_request_hooks;
use crate::mcp_openai_file::prepare_mcp_tool_arguments_for_openai_files;
use crate::mcp_tool_approval_templates::RenderedMcpToolApprovalParam;
use crate::mcp_tool_approval_templates::render_mcp_tool_approval_template;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::tools::hook_names::HookToolName;
use crate::tools::sandboxing::PermissionRequestPayload;
use crate::turn_metadata::McpTurnMetadataContext;
use codex_analytics::AppInvocation;
use codex_analytics::InvocationType;
use codex_analytics::build_track_events_context;
use codex_config::ConfigLayerSource;
use codex_config::types::AppToolApproval;
use codex_connectors::AppToolPolicy;
use codex_connectors::AppToolPolicyEvaluator;
use codex_connectors::AppToolPolicyInput;
use codex_features::Feature;
use codex_hooks::PermissionRequestDecision;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::MCP_TOOL_CODEX_APPS_META_KEY;
use codex_mcp::McpConnectionManager;
use codex_mcp::McpOutputContractError;
use codex_mcp::mcp_tool_contract_matches;
use codex_mcp::McpPermissionPromptAutoApproveContext;
use codex_mcp::SandboxState;
use codex_mcp::ToolInfo;
use codex_mcp::auth_elicitation_completed_result;
use codex_mcp::build_auth_elicitation_plan;
use codex_mcp::declared_openai_file_input_param_names;
use codex_mcp::mcp_permission_prompt_is_auto_approved;
use codex_mcp::tool_is_model_visible;
use codex_protocol::approvals::ElicitationRequest;
use codex_protocol::items::McpToolCallError;
use codex_protocol::items::McpToolCallItem;
use codex_protocol::items::McpToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::mcp::with_tool_call_progress_token_meta;
use codex_protocol::mcp::with_tool_call_thread_id_meta;
use codex_protocol::mcp_approval_meta::APPROVAL_KIND_KEY as MCP_TOOL_APPROVAL_KIND_KEY;
use codex_protocol::mcp_approval_meta::APPROVAL_KIND_MCP_TOOL_CALL as MCP_TOOL_APPROVAL_KIND_MCP_TOOL_CALL;
use codex_protocol::mcp_approval_meta::CONNECTOR_DESCRIPTION_KEY as MCP_TOOL_APPROVAL_CONNECTOR_DESCRIPTION_KEY;
use codex_protocol::mcp_approval_meta::CONNECTOR_ID_KEY as MCP_TOOL_APPROVAL_CONNECTOR_ID_KEY;
use codex_protocol::mcp_approval_meta::CONNECTOR_NAME_KEY as MCP_TOOL_APPROVAL_CONNECTOR_NAME_KEY;
use codex_protocol::mcp_approval_meta::PERSIST_ALWAYS as MCP_TOOL_APPROVAL_PERSIST_ALWAYS;
use codex_protocol::mcp_approval_meta::PERSIST_KEY as MCP_TOOL_APPROVAL_PERSIST_KEY;
use codex_protocol::mcp_approval_meta::PERSIST_SESSION as MCP_TOOL_APPROVAL_PERSIST_SESSION;
use codex_protocol::mcp_approval_meta::SOURCE_CONNECTOR as MCP_TOOL_APPROVAL_SOURCE_CONNECTOR;
use codex_protocol::mcp_approval_meta::SOURCE_KEY as MCP_TOOL_APPROVAL_SOURCE_KEY;
use codex_protocol::mcp_approval_meta::TOOL_DESCRIPTION_KEY as MCP_TOOL_APPROVAL_TOOL_DESCRIPTION_KEY;
use codex_protocol::mcp_approval_meta::TOOL_PARAMS_DISPLAY_KEY as MCP_TOOL_APPROVAL_TOOL_PARAMS_DISPLAY_KEY;
use codex_protocol::mcp_approval_meta::TOOL_PARAMS_KEY as MCP_TOOL_APPROVAL_TOOL_PARAMS_KEY;
use codex_protocol::mcp_approval_meta::TOOL_TITLE_KEY as MCP_TOOL_APPROVAL_TOOL_TITLE_KEY;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::McpInvocation;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::request_user_input::RequestUserInputAnswer;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use codex_protocol::request_user_input::RequestUserInputQuestionOption;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_rmcp_client::ElicitationAction;
use codex_rmcp_client::ElicitationResponse;
use codex_rmcp_client::is_timeout_error;
use codex_rmcp_client::is_transport_failure;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use codex_utils_pty::DEFAULT_OUTPUT_BYTES_CAP;
use rmcp::model::ToolAnnotations;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use sha2::Digest;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use toml_edit::value;
use tracing::Instrument;
use tracing::Span;
use tracing::error;
use tracing::field::Empty;
use url::Url;

mod telemetry;

use telemetry::McpCallMetricOutcome;
use telemetry::emit_mcp_call_metrics;
use telemetry::mcp_call_metric_outcome;
use telemetry::record_mcp_call_outcome_span_telemetry;

const MCP_RESULT_TELEMETRY_META_KEY: &str = "codex/telemetry";
const MCP_RESULT_TELEMETRY_SPAN_KEY: &str = "span";
const MCP_RESULT_TELEMETRY_TARGET_ID_KEY: &str = "target_id";
const MCP_RESULT_TELEMETRY_DID_TRIGGER_SERVER_USER_FLOW_KEY: &str = "did_trigger_server_user_flow";
const MCP_RESULT_TELEMETRY_TARGET_ID_SPAN_ATTR: &str = "codex.mcp.target.id";
const MCP_RESULT_TELEMETRY_SERVER_USER_FLOW_SPAN_ATTR: &str =
    "codex.mcp.server_user_flow.triggered";
const MCP_RESULT_TELEMETRY_TARGET_ID_MAX_CHARS: usize = 256;
const MCP_TOOL_CALL_EVENT_RESULT_MAX_BYTES: usize = DEFAULT_OUTPUT_BYTES_CAP;
// Dropping the in-flight request stops local work, but the MCP transport does not
// currently provide an acknowledgement that the remote server stopped too.
const MCP_TOOL_CALL_NOT_DISPATCHED_MESSAGE: &str =
    "MCP tool call aborted by user before dispatch; the remote tool was not invoked";
const MCP_TOOL_CALL_CANCELLED_MESSAGE: &str =
    "MCP tool call cancellation requested; remote completion status is unknown";

/// Handles the specified tool call and dispatches the appropriate MCP tool-call
/// item lifecycle events to the `Session`.
pub(crate) async fn handle_mcp_tool_call(
    sess: Arc<Session>,
    step_context: &Arc<StepContext>,
    call_id: String,
    tool_info: &ToolInfo,
    arguments: JsonValue,
    cancellation_token: CancellationToken,
) -> HandledMcpToolCall {
    let turn_context = &step_context.turn;
    let manager = step_context.mcp.manager();
    let sampled_server = tool_info.server_name.clone();
    let sampled_tool_name = tool_info.tool.name.to_string();
    let owner_call_id = format!("{}/{call_id}", turn_context.sub_id);
    let failure_receipt = |failure: McpFailure| {
        failure.into_tool_failure(&owner_call_id, &sampled_server, &sampled_tool_name)
    };
    // Dispatch already parsed and validated the exact post-hook argument object.
    let arguments_value = Some(arguments);
    if cancellation_token.is_cancelled() {
        return HandledMcpToolCall {
            result: CallToolResult::from_error_text(
                MCP_TOOL_CALL_NOT_DISPATCHED_MESSAGE.to_string(),
            ),
            failure: Some(failure_receipt(McpFailure::not_admitted(
                ToolFailureCode::Cancelled,
                "cancelled_before_dispatch",
            ))),
            tool_input: arguments_value
                .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new())),
        };
    }
    let live_tool_info = manager.tool_info(&sampled_server, &sampled_tool_name).await;
    let Some(live_tool_info) = live_tool_info.filter(tool_is_model_visible) else {
        let invocation = McpInvocation {
            server: sampled_server.clone(),
            tool: sampled_tool_name.clone(),
            arguments: arguments_value.clone(),
        };
        let result = notify_mcp_tool_call_skip(
            sess.as_ref(),
            turn_context.as_ref(),
            &call_id,
            invocation,
            McpToolCallItemMetadata::from_tool_metadata(&sampled_server, None),
            format!(
                "MCP tool `{sampled_server}/{sampled_tool_name}` is no longer available to the model"
            ),
        )
        .await;
        let status = if result.is_ok() { "ok" } else { "error" };
        let outcome = McpCallMetricOutcome::from_status(status);
        emit_mcp_call_metrics(
            turn_context.as_ref(),
            &outcome,
            &sampled_server,
            &sampled_tool_name,
            /*connector_id*/ None,
            /*connector_name*/ None,
            /*duration*/ None,
        );
        return HandledMcpToolCall {
            result: CallToolResult::from_result(result),
            failure: Some(failure_receipt(McpFailure::not_admitted(
                ToolFailureCode::StaleInput,
                "catalog_unavailable",
            ))),
            tool_input: arguments_value
                .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new())),
        };
    };
    let server = live_tool_info.server_name.clone();
    let tool_name = live_tool_info.tool.name.to_string();
    let hook_tool_name = live_mcp_hook_tool_name(&live_tool_info);
    let metadata = tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => {
            return HandledMcpToolCall {
                result: CallToolResult::from_error_text(
                    MCP_TOOL_CALL_NOT_DISPATCHED_MESSAGE.to_string(),
                ),
                failure: Some(failure_receipt(McpFailure::not_admitted(
                    ToolFailureCode::Cancelled,
                    "cancelled_before_dispatch",
                ))),
                tool_input: arguments_value
                    .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new())),
            };
        }
        metadata = mcp_tool_metadata_from_tool_info(
            sess.as_ref(),
            manager,
            &live_tool_info,
        ) => Some(metadata),
    };
    let invocation = McpInvocation {
        server: server.clone(),
        tool: tool_name.clone(),
        arguments: arguments_value,
    };
    let item_metadata = McpToolCallItemMetadata::from_tool_metadata(&server, metadata.as_ref());
    if !mcp_tool_contract_matches(tool_info, &live_tool_info) {
        let result = notify_mcp_tool_call_skip(
            sess.as_ref(),
            turn_context.as_ref(),
            &call_id,
            invocation.clone(),
            item_metadata,
            changed_mcp_contract_message(&live_tool_info),
        )
        .await;
        emit_mcp_call_metrics(
            turn_context.as_ref(),
            &McpCallMetricOutcome::from_status("error"),
            &server,
            &tool_name,
            live_tool_info.connector_id.as_deref(),
            live_tool_info.connector_name.as_deref(),
            /*duration*/ None,
        );
        return HandledMcpToolCall {
            result: CallToolResult::from_result(result),
            failure: Some(failure_receipt(McpFailure::not_admitted(
                ToolFailureCode::StaleInput,
                "catalog_contract_changed",
            ))),
            tool_input: invocation.arguments
                .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new())),
        };
    }
    let connector_id = live_tool_info.connector_id.clone();
    let connector_name = live_tool_info.connector_name.clone();
    let app_tool_policy = if server == CODEX_APPS_MCP_SERVER_NAME {
        let annotations = metadata
            .as_ref()
            .and_then(|metadata| metadata.annotations.as_ref());
        let evaluator = match AppToolPolicyEvaluator::new(&turn_context.config.config_layer_stack) {
            Ok(evaluator) => evaluator,
            Err(error) => {
                let result = notify_mcp_tool_call_skip(
                    sess.as_ref(),
                    turn_context.as_ref(),
                    &call_id,
                    invocation.clone(),
                    item_metadata.clone(),
                    format!("MCP tool call blocked: {error}"),
                )
                .await;
                emit_mcp_call_metrics(
                    turn_context.as_ref(),
                    &McpCallMetricOutcome::from_status("error"),
                    &server,
                    &tool_name,
                    connector_id.as_deref(),
                    connector_name.as_deref(),
                    None,
                );
                return HandledMcpToolCall {
                    result: CallToolResult::from_result(result),
                    failure: Some(failure_receipt(McpFailure::not_admitted(
                        ToolFailureCode::PermissionDenied,
                        "app_policy_evaluation",
                    ))),
                    tool_input: invocation.arguments
                        .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new())),
                };
            }
        };
        evaluator.policy(AppToolPolicyInput {
            connector_id: metadata
                .as_ref()
                .and_then(|metadata| metadata.connector_id.as_deref()),
            tool_name: &tool_name,
            tool_title: metadata
                .as_ref()
                .and_then(|metadata| metadata.tool_title.as_deref()),
            destructive_hint: annotations.and_then(|annotations| annotations.destructive_hint),
            open_world_hint: annotations.and_then(|annotations| annotations.open_world_hint),
        })
    } else {
        AppToolPolicy::default()
    };
    if server == CODEX_APPS_MCP_SERVER_NAME && !app_tool_policy.enabled {
        let result = notify_mcp_tool_call_skip(
            sess.as_ref(),
            turn_context.as_ref(),
            &call_id,
            invocation.clone(),
            item_metadata.clone(),
            "MCP tool call blocked by app configuration".to_string(),
        )
        .await;
        let status = if result.is_ok() { "ok" } else { "error" };
        let outcome = McpCallMetricOutcome::from_status(status);
        emit_mcp_call_metrics(
            turn_context.as_ref(),
            &outcome,
            &server,
            &tool_name,
            connector_id.as_deref(),
            connector_name.as_deref(),
            /*duration*/ None,
        );
        return HandledMcpToolCall {
            result: CallToolResult::from_result(result),
            failure: Some(failure_receipt(McpFailure::not_admitted(
                ToolFailureCode::PermissionDenied,
                "app_policy_disabled",
            ))),
            tool_input: invocation.arguments
                .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new())),
        };
    }
    notify_mcp_tool_call_started(
        sess.as_ref(),
        turn_context.as_ref(),
        &call_id,
        invocation.clone(),
        item_metadata.clone(),
    )
    .await;
    let lifecycle_started = Instant::now();
    let fallback_tool_input = || {
        invocation.arguments.clone().unwrap_or_else(|| JsonValue::Object(serde_json::Map::new()))
    };
    let observation = McpDispatchObservation::default();
    let operation = async {
        let approval_mode = if server == CODEX_APPS_MCP_SERVER_NAME {
            app_tool_policy.approval
        } else {
            manager.tool_approval_mode(&server, &tool_name)
        };

        if let Some(decision) = maybe_request_mcp_tool_approval(
            &sess,
            step_context,
            &call_id,
            &invocation,
            &hook_tool_name,
            metadata.as_ref(),
            approval_mode,
        )
        .await
        {
            match decision {
                McpToolApprovalDecision::Accept
                | McpToolApprovalDecision::AcceptForSession
                | McpToolApprovalDecision::AcceptAndRemember => {}
                McpToolApprovalDecision::Decline { message } => {
                    return McpToolCallOutcome::skipped(
                        message.unwrap_or_else(|| "user rejected MCP tool call".to_string()),
                        fallback_tool_input(),
                        McpFailure::not_admitted(
                            ToolFailureCode::PermissionDenied,
                            "approval_declined",
                        ),
                    );
                }
                McpToolApprovalDecision::Cancel => {
                    return McpToolCallOutcome::skipped(
                        "user cancelled MCP tool call".to_string(),
                        fallback_tool_input(),
                        McpFailure::not_admitted(ToolFailureCode::Cancelled, "approval_cancelled"),
                    );
                }
            }
        }

        execute_approved_mcp_tool_call(
            sess.as_ref(),
            step_context.as_ref(),
            &call_id,
            &invocation,
            &live_tool_info,
            metadata.as_ref(),
            &observation,
        )
        .await
    };
    let outcome = {
        tokio::pin!(operation);
        tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => McpToolCallOutcome::cancelled(
                fallback_tool_input(),
                lifecycle_started.elapsed(),
                observation.attempted.load(Ordering::Acquire),
                observation.file_staging_possible.load(Ordering::Acquire),
            ),
            outcome = &mut operation => outcome,
        }
    };

    notify_mcp_tool_call_completed(
        sess.as_ref(),
        turn_context.as_ref(),
        &call_id,
        invocation,
        item_metadata,
        outcome.duration,
        truncate_mcp_tool_result_for_event(&outcome.result),
    )
    .await;

    if outcome.track_codex_app_usage {
        maybe_track_codex_app_used(
            sess.as_ref(),
            turn_context.as_ref(),
            &server,
            connector_id.as_deref(),
            connector_name.as_deref(),
        )
        .await;
    }

    let metric_outcome = mcp_call_metric_outcome(&outcome.result);
    emit_mcp_call_metrics(
        turn_context.as_ref(),
        &metric_outcome,
        &server,
        &tool_name,
        connector_id.as_deref(),
        connector_name.as_deref(),
        outcome.metric_duration,
    );

    HandledMcpToolCall {
        result: CallToolResult::from_result(outcome.result),
        tool_input: outcome.tool_input,
        failure: outcome.failure.map(failure_receipt),
    }
}

fn changed_mcp_contract_message(tool_info: &ToolInfo) -> String {
    format!(
        "MCP tool contract changed since authorization; no tool was executed. Refresh discovery before retrying. Current contract: {}",
        serde_json::json!({
            "name": tool_info.canonical_tool_name(),
            "input_schema": tool_info.tool.input_schema,
            "annotations": tool_info.tool.annotations,
        })
    )
}

fn live_mcp_hook_tool_name(tool_info: &ToolInfo) -> HookToolName {
    HookToolName::mcp(&tool_info.server_name, &tool_info.tool.name)
}

pub(crate) struct HandledMcpToolCall {
    pub(crate) result: CallToolResult,
    pub(crate) tool_input: JsonValue,
    pub(crate) failure: Option<ToolFailure>,
}

#[derive(Default)]
struct McpDispatchObservation {
    attempted: AtomicBool,
    file_staging_possible: AtomicBool,
}

#[derive(Clone, Copy)]
enum McpFailureState {
    NotAdmitted { file_staging_possible: bool },
    DispatchAttempted,
    ResponseReceived,
}

#[derive(Clone, Copy)]
struct McpFailure {
    code: ToolFailureCode,
    phase: &'static str,
    state: McpFailureState,
}

impl McpFailure {
    fn not_admitted(code: ToolFailureCode, phase: &'static str) -> Self {
        Self::before_dispatch(code, phase, false)
    }

    fn before_dispatch(
        code: ToolFailureCode,
        phase: &'static str,
        file_staging_possible: bool,
    ) -> Self {
        Self {
            code,
            phase,
            state: McpFailureState::NotAdmitted { file_staging_possible },
        }
    }

    fn into_tool_failure(self, owner_call_id: &str, server: &str, tool: &str) -> ToolFailure {
        let (mut failure, dispatch) = match self.state {
            McpFailureState::NotAdmitted { file_staging_possible } => {
                let mut failure = if file_staging_possible {
                    ToolFailure::new(
                        self.code,
                        "MCP tools/call was not dispatched; uploaded-file cleanup is not established.",
                    )
                } else {
                    ToolFailure::no_effects(self.code, "MCP tools/call was not dispatched.")
                };
                failure.execution_state = ToolExecutionState::NotStarted;
                failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
                (failure, "not_admitted")
            }
            McpFailureState::DispatchAttempted => (
                ToolFailure::new(
                    self.code,
                    "MCP dispatch was attempted; remote completion and effects are unknown.",
                ),
                "dispatch_attempted",
            ),
            McpFailureState::ResponseReceived => (
                ToolFailure::new(
                    self.code,
                    "MCP responded, but the failure does not establish remote effects.",
                )
                .with_completed_execution(),
                "response_received",
            ),
        };
        if failure.effects == codex_protocol::tool_failure::ToolEffectsState::Unknown {
            failure.safe_next_actions = vec![
                "Check the originating MCP operation and reconcile external state before retrying. Do not automatically replay it.".into(),
            ];
        }
        // This identity is for reconciliation; the adapter has no remote
        // status/recovery tool it can authorize or advertise here.
        failure.details = Some(serde_json::json!({
            "owner_call_id": owner_call_id,
            "server": server,
            "tool": tool,
            "dispatch": dispatch,
            "phase": self.phase,
        }));
        failure
    }
}

struct McpToolCallOutcome {
    result: Result<CallToolResult, String>,
    failure: Option<McpFailure>,
    tool_input: JsonValue,
    duration: Duration,
    metric_duration: Option<Duration>,
    track_codex_app_usage: bool,
}

impl McpToolCallOutcome {
    fn skipped(message: String, tool_input: JsonValue, failure: McpFailure) -> Self {
        Self {
            result: Err(message),
            failure: Some(failure),
            tool_input,
            duration: Duration::ZERO,
            metric_duration: None,
            track_codex_app_usage: false,
        }
    }

    fn cancelled(
        tool_input: JsonValue,
        duration: Duration,
        dispatched: bool,
        file_staging_possible: bool,
    ) -> Self {
        let failure = if dispatched {
            McpFailure {
                code: ToolFailureCode::Cancelled,
                phase: "cancelled_after_dispatch_attempt",
                state: McpFailureState::DispatchAttempted,
            }
        } else {
            McpFailure::before_dispatch(
                ToolFailureCode::Cancelled,
                "cancelled_before_dispatch",
                file_staging_possible,
            )
        };
        Self {
            result: Err(if dispatched {
                MCP_TOOL_CALL_CANCELLED_MESSAGE
            } else {
                MCP_TOOL_CALL_NOT_DISPATCHED_MESSAGE
            }
            .to_string()),
            failure: Some(failure),
            tool_input,
            duration,
            metric_duration: Some(duration),
            track_codex_app_usage: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct McpToolCallItemMetadata {
    connector_id: Option<String>,
    link_id: Option<String>,
    mcp_app_resource_uri: Option<String>,
    app_name: Option<String>,
    template_id: Option<String>,
    action_name: Option<String>,
    plugin_id: Option<String>,
}

impl McpToolCallItemMetadata {
    fn from_tool_metadata(server: &str, metadata: Option<&McpToolApprovalMetadata>) -> Self {
        let trusted_mcp_app_metadata = if server == CODEX_APPS_MCP_SERVER_NAME {
            metadata
        } else {
            None
        };
        Self {
            connector_id: trusted_mcp_app_metadata
                .and_then(|metadata| metadata.connector_id.clone()),
            link_id: trusted_mcp_app_metadata.and_then(|metadata| metadata.link_id.clone()),
            mcp_app_resource_uri: metadata
                .and_then(|metadata| metadata.mcp_app_resource_uri.clone()),
            app_name: trusted_mcp_app_metadata.and_then(|metadata| metadata.connector_name.clone()),
            template_id: trusted_mcp_app_metadata.and_then(|metadata| metadata.template_id.clone()),
            action_name: trusted_mcp_app_metadata
                .and_then(|metadata| metadata.codex_apps_meta.as_ref())
                .and_then(|meta| meta.get(MCP_TOOL_RESOURCE_URI_META_KEY))
                .and_then(serde_json::Value::as_str)
                .and_then(|resource_uri| resource_uri.trim_matches('/').rsplit('/').next())
                .filter(|action_name| !action_name.is_empty())
                .map(str::to_string),
            plugin_id: metadata.and_then(|metadata| metadata.plugin_id.clone()),
        }
    }
}

async fn execute_approved_mcp_tool_call(
    sess: &Session,
    step_context: &StepContext,
    call_id: &str,
    invocation: &McpInvocation,
    tool_info: &ToolInfo,
    metadata: Option<&McpToolApprovalMetadata>,
    observation: &McpDispatchObservation,
) -> McpToolCallOutcome {
    let turn_context = step_context.turn.as_ref();
    let server = invocation.server.as_str();
    let tool_name = invocation.tool.as_str();
    let arguments_value = &invocation.arguments;
    let connector_id = tool_info.connector_id.as_deref();
    let connector_name = tool_info.connector_name.as_deref();
    let server_origin = tool_info.server_origin.as_deref();

    // Approval may wait on user input. Do not carry its authority over a catalog
    // change, even when the sampled contract was current at handler entry.
    match step_context
        .mcp
        .manager()
        .tool_info(server, tool_name)
        .await
    {
        Some(live) if mcp_tool_contract_matches(tool_info, &live) => {}
        live => {
            return McpToolCallOutcome::skipped(
                live.as_ref()
                    .map(changed_mcp_contract_message)
                    .unwrap_or_else(|| {
                        "MCP tool is no longer available; no tool was executed".to_string()
                    }),
                arguments_value
                    .clone()
                    .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new())),
                McpFailure::not_admitted(
                    ToolFailureCode::StaleInput,
                    "catalog_changed_during_approval",
                ),
            );
        }
    }

    let current_metadata =
        mcp_tool_metadata_from_tool_info(sess, step_context.mcp.manager(), tool_info).await;
    if metadata.and_then(|metadata| metadata.authority.as_ref())
        != current_metadata.authority.as_ref()
    {
        return McpToolCallOutcome::skipped(
            "MCP provider authority changed during approval; no tool was executed. Request fresh consent.".into(),
            arguments_value.clone().unwrap_or_else(|| JsonValue::Object(serde_json::Map::new())),
            McpFailure::not_admitted(ToolFailureCode::PermissionDenied, "authority_changed_during_approval"),
        );
    }

    let start = Instant::now();
    let preparation_timing_guard = turn_context.turn_timing_state.begin_tool_execution();
    let file_params = metadata.and_then(|metadata| metadata.openai_file_input_params.as_deref());
    // A pre-send failure can still leave uploads with the existing cleanup
    // owner. Do not claim that stage had no effects while cleanup is unproven.
    let may_stage_files = file_params.is_some_and(|params| {
        arguments_value.as_ref().and_then(JsonValue::as_object).is_some_and(|arguments| {
            params.iter().any(|param| arguments.contains_key(param))
        })
    });
    observation.file_staging_possible.store(may_stage_files, Ordering::Release);
    let rewrite =
        prepare_mcp_tool_arguments_for_openai_files(sess, step_context, arguments_value.as_ref(), file_params)
            .await;
    drop(preparation_timing_guard);
    let tool_input = rewrite
        .as_ref()
        .ok()
        .and_then(|prepared| prepared.arguments.as_ref())
        .or(arguments_value.as_ref())
        .cloned()
        .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new()));
    let span = mcp_tool_call_span(
        sess,
        turn_context,
        McpToolCallSpanFields {
            server_name: server,
            tool_name,
            call_id,
            server_origin,
            connector_id,
            connector_name,
        },
    );
    let (result, failure) = async {
        let rewritten_arguments = match rewrite {
            Ok(arguments) => arguments,
            Err(error) => {
                return (
                    Err(error),
                    Some(McpFailure::before_dispatch(
                        ToolFailureCode::Failed,
                        "file_preparation",
                        may_stage_files,
                    )),
                );
            }
        };
        execute_mcp_tool_call(
            sess,
            step_context,
            call_id,
            invocation,
            tool_info,
            rewritten_arguments,
            metadata,
            observation,
        )
        .await
    }
    .instrument(span.clone())
    .await;
    record_mcp_result_span_telemetry(&span, &result);
    if let Err(error) = &result {
        tracing::warn!("MCP tool call error: {error:?}");
    }
    let duration = start.elapsed();
    McpToolCallOutcome {
        result,
        failure,
        tool_input,
        duration,
        metric_duration: Some(duration),
        track_codex_app_usage: true,
    }
}

fn mcp_tool_call_span(
    session: &Session,
    turn_context: &TurnContext,
    fields: McpToolCallSpanFields<'_>,
) -> Span {
    let transport = match fields.server_origin {
        Some("stdio") => Some("stdio"),
        Some("in_process") => Some("in_process"),
        Some(_) => Some("streamable_http"),
        None => None,
    };
    let span = tracing::info_span!(
        "mcp.tools.call",
        otel.kind = "client",
        rpc.system = "jsonrpc",
        rpc.method = "tools/call",
        mcp.server.name = fields.server_name,
        mcp.server.origin = fields.server_origin,
        mcp.transport = transport,
        mcp.connector.id = fields.connector_id,
        mcp.connector.name = fields.connector_name,
        tool.name = fields.tool_name,
        tool.call_id = fields.call_id,
        conversation.id = %session.thread_id,
        session.id = %session.thread_id,
        turn.id = turn_context.sub_id.as_str(),
        server.address = Empty,
        server.port = Empty,
        codex.mcp.target.id = Empty,
        codex.mcp.server_user_flow.triggered = Empty,
        error.type = Empty,
        codex.mcp.error.code = Empty,
    );
    record_server_fields(&span, fields.server_origin);
    span
}

struct McpToolCallSpanFields<'a> {
    server_name: &'a str,
    tool_name: &'a str,
    call_id: &'a str,
    server_origin: Option<&'a str>,
    connector_id: Option<&'a str>,
    connector_name: Option<&'a str>,
}

fn record_server_fields(span: &Span, url: Option<&str>) {
    if span.is_disabled() {
        return;
    }
    let Some(url) = url else {
        return;
    };
    let Ok(parsed) = Url::parse(url) else {
        return;
    };
    if let Some(host) = parsed.host_str() {
        span.record("server.address", host);
    }
    if let Some(port) = parsed.port_or_known_default() {
        span.record("server.port", port as i64);
    }
}

fn record_mcp_result_span_telemetry(span: &Span, result: &Result<CallToolResult, String>) {
    if span.is_disabled() {
        return;
    }
    record_mcp_call_outcome_span_telemetry(span, result);

    let Some(span_telemetry) = result
        .as_ref()
        .ok()
        .and_then(|result| result.meta.as_ref())
        .and_then(JsonValue::as_object)
        .and_then(|meta| meta.get(MCP_RESULT_TELEMETRY_META_KEY))
        .and_then(JsonValue::as_object)
        .and_then(|telemetry| telemetry.get(MCP_RESULT_TELEMETRY_SPAN_KEY))
        .and_then(JsonValue::as_object)
    else {
        return;
    };

    if let Some(target_id) = span_telemetry
        .get(MCP_RESULT_TELEMETRY_TARGET_ID_KEY)
        .and_then(JsonValue::as_str)
        .filter(|target_id| !target_id.is_empty())
    {
        span.record(
            MCP_RESULT_TELEMETRY_TARGET_ID_SPAN_ATTR,
            truncate_str_to_char_boundary(target_id, MCP_RESULT_TELEMETRY_TARGET_ID_MAX_CHARS),
        );
    }

    if let Some(did_trigger_server_user_flow) = span_telemetry
        .get(MCP_RESULT_TELEMETRY_DID_TRIGGER_SERVER_USER_FLOW_KEY)
        .and_then(JsonValue::as_bool)
    {
        span.record(
            MCP_RESULT_TELEMETRY_SERVER_USER_FLOW_SPAN_ATTR,
            did_trigger_server_user_flow,
        );
    }
}

fn truncate_str_to_char_boundary(value: &str, max_chars: usize) -> &str {
    match value.char_indices().nth(max_chars) {
        Some((index, _)) => &value[..index],
        None => value,
    }
}

async fn execute_mcp_tool_call(
    sess: &Session,
    step_context: &StepContext,
    call_id: &str,
    invocation: &McpInvocation,
    tool_info: &ToolInfo,
    rewritten_arguments: crate::mcp_openai_file::PreparedOpenAiArguments,
    metadata: Option<&McpToolApprovalMetadata>,
    observation: &McpDispatchObservation,
) -> (Result<CallToolResult, String>, Option<McpFailure>) {
    let dispatched = &observation.attempted;
    let may_stage_files = observation.file_staging_possible.load(Ordering::Acquire);
    let turn_context = step_context.turn.as_ref();
    let tool_execution_timing_guard = turn_context.turn_timing_state.begin_tool_execution();
    let request_meta =
        build_mcp_tool_call_request_meta(turn_context, &invocation.server, call_id, metadata);
    let manager = step_context.mcp.manager();
    let request_meta = with_tool_call_thread_id_meta(request_meta, &sess.thread_id.to_string());
    let request_meta = match augment_mcp_tool_request_meta_with_sandbox_state(
        step_context,
        manager,
        &invocation.server,
        request_meta,
    )
    .await
    {
        Ok(request_meta) => request_meta,
        Err(error) => {
            return (
                Err(format!("failed to build MCP tool request metadata: {error:#}")),
                Some(McpFailure::before_dispatch(
                    ToolFailureCode::Failed,
                    "request_metadata",
                    may_stage_files,
                )),
            );
        }
    };
    let request_meta =
        with_tool_call_progress_token_meta(request_meta, turn_context.sub_id.as_str(), call_id);
    let (arguments, upload_custody) = rewritten_arguments.into_dispatch(invocation.arguments.as_ref(), dispatched);
    let on_dispatch = || turn_context.record_dispatched_mcp_server(&invocation.server);
    let result = manager
        .call_tool_with_contract_observing_dispatch(
            tool_info,
            arguments,
            request_meta,
            dispatched,
            &on_dispatch,
        )
        .await;
    drop(upload_custody);
    drop(tool_execution_timing_guard);
    let raw_server_result = match result {
        Ok(result) => result,
        Err(error) => match error.downcast::<McpOutputContractError>() {
            Ok(error) => {
                let mut failure = CallToolResult::from_error_text(format!(
                    "{error}. The following server content is unvalidated."
                ));
                failure.content.extend(error.into_unvalidated_response().content);
                // Do not pass invalid structured data to successful-result
                // consumers, or process its metadata as an auth request.
                return (
                    Ok(failure),
                    Some(McpFailure {
                        code: ToolFailureCode::Failed,
                        phase: "output_contract",
                        state: McpFailureState::ResponseReceived,
                    }),
                );
            }
            Err(error) => {
                let code = if is_timeout_error(&error) {
                    ToolFailureCode::TimedOut
                } else if error.is::<codex_mcp::McpInputContractError>() {
                    ToolFailureCode::InvalidInput
                } else {
                    ToolFailureCode::Failed
                };
                let failure = if dispatched.load(Ordering::Acquire) {
                    McpFailure {
                        code,
                        phase: if is_transport_failure(&error) {
                            "transport"
                        } else {
                            "call_without_valid_response"
                        },
                        state: McpFailureState::DispatchAttempted,
                    }
                } else {
                    McpFailure::before_dispatch(
                        code,
                        "call_not_admitted",
                        may_stage_files,
                    )
                };
                return (Err(format!("tool call error: {error:?}")), Some(failure));
            }
        },
    };
    let result = maybe_request_codex_apps_auth_elicitation(
        sess,
        turn_context,
        manager,
        call_id,
        &invocation.server,
        metadata,
        raw_server_result,
    )
    .await;
    let failure = (!result.success()).then_some(McpFailure {
        code: ToolFailureCode::Failed,
        phase: "response_failure",
        state: McpFailureState::ResponseReceived,
    });
    (Ok(result), failure)
}

async fn maybe_request_codex_apps_auth_elicitation(
    sess: &Session,
    turn_context: &TurnContext,
    manager: &McpConnectionManager,
    call_id: &str,
    server: &str,
    metadata: Option<&McpToolApprovalMetadata>,
    result: CallToolResult,
) -> CallToolResult {
    let auth_preparation_timing_guard = turn_context.turn_timing_state.begin_tool_execution();
    if !manager.is_host_owned_codex_apps_server(server) {
        return result;
    }

    if !turn_context
        .config
        .features
        .enabled(Feature::AuthElicitation)
    {
        return result;
    }

    match turn_context.approval_policy.value() {
        AskForApproval::Never => return result,
        AskForApproval::Granular(granular_config) if !granular_config.allows_mcp_elicitations() => {
            return result;
        }
        AskForApproval::OnRequest | AskForApproval::UnlessTrusted | AskForApproval::Granular(_) => {
        }
    }

    let connector_id = metadata.and_then(|metadata| metadata.connector_id.as_deref());
    let connector_name = metadata.and_then(|metadata| metadata.connector_name.as_deref());
    let install_url = connector_id.map(|connector_id| {
        codex_connectors::metadata::connector_install_url(
            connector_name.unwrap_or(connector_id),
            connector_id,
        )
    });
    let Some(plan) =
        build_auth_elicitation_plan(call_id, &result, connector_id, connector_name, install_url)
    else {
        return result;
    };

    let request_id = rmcp::model::RequestId::String(plan.elicitation.elicitation_id.clone().into());
    let request = ElicitationRequest::Url {
        meta: Some(plan.elicitation.meta),
        message: plan.elicitation.message,
        url: plan.elicitation.url,
        elicitation_id: plan.elicitation.elicitation_id,
    };
    // User consent is an interactive wait, not active tool machine time.
    drop(auth_preparation_timing_guard);
    let response = sess
        .request_mcp_server_elicitation(
            turn_context,
            CODEX_APPS_MCP_SERVER_NAME.to_string(),
            request_id,
            request,
        )
        .await
        .response;
    let _auth_completion_timing_guard = turn_context.turn_timing_state.begin_tool_execution();
    if !response
        .as_ref()
        .is_some_and(|response| response.action == ElicitationAction::Accept)
    {
        return result;
    }

    if let Err(err) = manager.hard_refresh_codex_apps_tools_cache().await {
        tracing::warn!("failed to refresh Codex Apps tools after connector auth: {err:#}");
        let mut failure = CallToolResult::from_error_text(format!(
            "Authentication for {} was requested and accepted, but refreshing its tools failed: {err:#}. The available tool list may be stale.",
            plan.auth_failure.connector_name,
        ));
        failure.meta = result.meta;
        return failure;
    }
    auth_elicitation_completed_result(&plan.auth_failure, result.meta)
}

async fn augment_mcp_tool_request_meta_with_sandbox_state(
    step_context: &StepContext,
    manager: &McpConnectionManager,
    server: &str,
    mut meta: Option<serde_json::Value>,
) -> anyhow::Result<Option<serde_json::Value>> {
    let turn_context = step_context.turn.as_ref();
    let supports_sandbox_state_meta = manager
        .server_supports_sandbox_state_meta_capability(server)
        .await
        .unwrap_or(false);
    if !supports_sandbox_state_meta {
        return Ok(meta);
    }

    let server_environment_id = manager
        .server_environment_id(server)
        .unwrap_or(codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID);
    let Some(sandbox_cwd) = sandbox_cwd_for_mcp_server(step_context, server_environment_id) else {
        return Ok(meta);
    };
    let permission_profile = turn_context.permission_profile();
    let sandbox_state = serde_json::to_value(SandboxState {
        permission_profile,
        sandbox_cwd,
    })?;

    match meta.as_mut() {
        Some(serde_json::Value::Object(map)) => {
            map.insert(
                codex_mcp::MCP_SANDBOX_STATE_META_CAPABILITY.to_string(),
                sandbox_state,
            );
        }
        Some(_) => {}
        None => {
            let mut map = serde_json::Map::new();
            map.insert(
                codex_mcp::MCP_SANDBOX_STATE_META_CAPABILITY.to_string(),
                sandbox_state,
            );
            meta = Some(serde_json::Value::Object(map));
        }
    }

    Ok(meta)
}

fn sandbox_cwd_for_mcp_server(step_context: &StepContext, environment_id: &str) -> Option<PathUri> {
    if let Some(environment) = step_context
        .environments
        .turn_environments
        .iter()
        .find(|environment| environment.environment_id == environment_id)
    {
        return Some(environment.cwd().clone());
    }

    if environment_id == codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID {
        return Some(step_context.turn.cwd_uri());
    }

    None
}

fn truncate_mcp_tool_result_for_event(
    result: &Result<CallToolResult, String>,
) -> Result<CallToolResult, String> {
    match result {
        Ok(result) => {
            let mut budget = EventPreviewBudget {
                bytes: MCP_TOOL_CALL_EVENT_RESULT_MAX_BYTES / 8,
                nodes: 512,
                truncated: false,
            };
            let mut content = Vec::new();
            for block in &result.content {
                if budget.nodes == 0 || budget.bytes == 0 {
                    budget.truncated = true;
                    break;
                }
                content.push(budget.project(block, 0));
            }
            let structured = result
                .structured_content
                .as_ref()
                .map(|value| budget.project(value, 0));
            let meta = result.meta.as_ref().map(|value| budget.project(value, 0));
            if !budget.truncated {
                return Ok(CallToolResult {
                    content,
                    structured_content: structured,
                    is_error: result.is_error,
                    meta,
                });
            }
            let preview = serde_json::json!({
                "content": content, "structuredContent": structured, "_meta": meta,
                "notice": "event preview truncated; this event does not contain the original result or certify its retention",
            })
            .to_string();
            Ok(CallToolResult {
                content: vec![serde_json::json!({"type": "text", "text": preview})],
                structured_content: None,
                is_error: result.is_error,
                meta: None,
            })
        }
        Err(message) if message.len() > MCP_TOOL_CALL_EVENT_RESULT_MAX_BYTES => {
            let end = message.floor_char_boundary(MCP_TOOL_CALL_EVENT_RESULT_MAX_BYTES);
            Err(format!("{} [event error truncated]", &message[..end]))
        }
        Err(message) => Err(message.clone()),
    }
}

// Bound traversal before serialization, including objects, keys, strings and
// nesting. In particular, never scan an entire base64 body or count omitted
// characters simply to display an event preview.
struct EventPreviewBudget {
    bytes: usize,
    nodes: usize,
    truncated: bool,
}

impl EventPreviewBudget {
    fn text(&mut self, value: &str) -> String {
        let end = value.floor_char_boundary(self.bytes.min(value.len()));
        self.bytes -= end;
        self.truncated |= end != value.len();
        value[..end].to_string()
    }

    fn project(&mut self, value: &JsonValue, depth: usize) -> JsonValue {
        if self.nodes == 0 || self.bytes == 0 || depth == 16 {
            self.truncated = true;
            return JsonValue::Null;
        }
        self.nodes -= 1;
        match value {
            JsonValue::String(text) => JsonValue::String(self.text(text)),
            JsonValue::Number(number) => {
                // With arbitrary_precision, a number can own a long string.
                let bytes = number.as_str().len();
                if bytes > self.bytes {
                    self.truncated = true;
                    return JsonValue::Null;
                }
                self.bytes -= bytes;
                JsonValue::Number(number.clone())
            }
            JsonValue::Array(values) => {
                let mut output = Vec::new();
                for value in values {
                    if self.nodes == 0 || self.bytes == 0 {
                        self.truncated = true;
                        break;
                    }
                    output.push(self.project(value, depth + 1));
                }
                JsonValue::Array(output)
            }
            JsonValue::Object(values) => {
                let mut output = serde_json::Map::new();
                for (key, value) in values {
                    if self.nodes == 0 || self.bytes == 0 {
                        self.truncated = true;
                        break;
                    }
                    let key = self.text(key);
                    // A key cut at the budget can equal an earlier delivered key;
                    // stop instead of replacing that property with a truncated value.
                    if output.contains_key(&key) {
                        self.truncated = true;
                        break;
                    }
                    output.insert(key, self.project(value, depth + 1));
                }
                JsonValue::Object(output)
            }
            value => value.clone(),
        }
    }
}

async fn notify_mcp_tool_call_started(
    sess: &Session,
    turn_context: &TurnContext,
    call_id: &str,
    invocation: McpInvocation,
    item_metadata: McpToolCallItemMetadata,
) {
    let McpInvocation {
        server,
        tool,
        arguments,
    } = invocation;
    let item = TurnItem::McpToolCall(McpToolCallItem {
        id: call_id.to_string(),
        server,
        tool,
        arguments: arguments.unwrap_or(JsonValue::Null),
        connector_id: item_metadata.connector_id,
        mcp_app_resource_uri: item_metadata.mcp_app_resource_uri,
        link_id: item_metadata.link_id,
        app_name: item_metadata.app_name,
        template_id: item_metadata.template_id,
        action_name: item_metadata.action_name,
        plugin_id: item_metadata.plugin_id,
        status: McpToolCallStatus::InProgress,
        result: None,
        error: None,
        duration: None,
    });
    sess.emit_turn_item_started(turn_context, &item).await;
}

async fn notify_mcp_tool_call_completed(
    sess: &Session,
    turn_context: &TurnContext,
    call_id: &str,
    invocation: McpInvocation,
    item_metadata: McpToolCallItemMetadata,
    duration: Duration,
    result: Result<CallToolResult, String>,
) {
    let (status, result, error) = match result {
        Ok(result) if result.is_error.unwrap_or(false) => {
            (McpToolCallStatus::Failed, Some(result), None)
        }
        Ok(result) => (McpToolCallStatus::Completed, Some(result), None),
        Err(message) => (
            McpToolCallStatus::Failed,
            None,
            Some(McpToolCallError { message }),
        ),
    };
    let McpInvocation {
        server,
        tool,
        arguments,
    } = invocation;
    let item = TurnItem::McpToolCall(McpToolCallItem {
        id: call_id.to_string(),
        server,
        tool,
        arguments: arguments.unwrap_or(JsonValue::Null),
        connector_id: item_metadata.connector_id,
        mcp_app_resource_uri: item_metadata.mcp_app_resource_uri,
        link_id: item_metadata.link_id,
        app_name: item_metadata.app_name,
        template_id: item_metadata.template_id,
        action_name: item_metadata.action_name,
        plugin_id: item_metadata.plugin_id,
        status,
        result,
        error,
        duration: Some(duration),
    });
    sess.emit_turn_item_completed(turn_context, item).await;
}

async fn maybe_track_codex_app_used(
    sess: &Session,
    turn_context: &TurnContext,
    server: &str,
    connector_id: Option<&str>,
    app_name: Option<&str>,
) {
    if server != CODEX_APPS_MCP_SERVER_NAME {
        return;
    }
    let connector_id = connector_id.map(str::to_string);
    let app_name = app_name.map(str::to_string);
    let invocation_type = if let Some(connector_id) = connector_id.as_deref() {
        let mentioned_connector_ids = sess.get_connector_selection().await;
        if mentioned_connector_ids.contains(connector_id) {
            InvocationType::Explicit
        } else {
            InvocationType::Implicit
        }
    } else {
        InvocationType::Implicit
    };

    let tracking = build_track_events_context(
        turn_context.model_info.slug.clone(),
        sess.thread_id.to_string(),
        turn_context.sub_id.clone(),
        turn_context.originator.clone(),
    );
    sess.services.analytics_events_client.track_app_used(
        tracking,
        AppInvocation {
            connector_id,
            app_name,
            invocation_type: Some(invocation_type),
        },
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum McpToolApprovalDecision {
    Accept,
    AcceptForSession,
    AcceptAndRemember,
    Decline { message: Option<String> },
    Cancel,
}

#[derive(Clone)]
pub(crate) struct McpToolApprovalMetadata {
    authority: Option<String>,
    persistent_authority: bool,
    annotations: Option<ToolAnnotations>,
    connector_id: Option<String>,
    link_id: Option<String>,
    connector_name: Option<String>,
    connector_description: Option<String>,
    plugin_id: Option<String>,
    tool_title: Option<String>,
    tool_description: Option<String>,
    mcp_app_resource_uri: Option<String>,
    template_id: Option<String>,
    codex_apps_meta: Option<serde_json::Map<String, serde_json::Value>>,
    openai_file_input_params: Option<Vec<String>>,
}

const MCP_TOOL_OPENAI_OUTPUT_TEMPLATE_META_KEY: &str = "openai/outputTemplate";
const MCP_TOOL_UI_RESOURCE_URI_META_KEY: &str = "ui/resourceUri";
const MCP_TOOL_LINK_ID_META_KEY: &str = "link_id";
const MCP_TOOL_PLUGIN_ID_META_KEY: &str = "plugin_id";
const MCP_TOOL_TEMPLATE_ID_META_KEY: &str = "template_id";
const MCP_TOOL_RESOURCE_URI_META_KEY: &str = "resource_uri";

fn build_mcp_tool_call_request_meta(
    turn_context: &TurnContext,
    server: &str,
    call_id: &str,
    metadata: Option<&McpToolApprovalMetadata>,
) -> Option<serde_json::Value> {
    let mut request_meta = serde_json::Map::new();

    if let Some(turn_metadata) = turn_context
        .turn_metadata_state
        .current_meta_value_for_mcp_request(McpTurnMetadataContext {
            model: turn_context.model_info.slug.as_str(),
            reasoning_effort: turn_context.effective_reasoning_effort(),
        })
    {
        request_meta.insert(
            crate::X_CODEX_TURN_METADATA_HEADER.to_string(),
            turn_metadata,
        );
    }

    if server == CODEX_APPS_MCP_SERVER_NAME {
        let mut codex_apps_meta = metadata
            .and_then(|metadata| metadata.codex_apps_meta.clone())
            .unwrap_or_default();
        codex_apps_meta.insert(
            "call_id".to_string(),
            serde_json::Value::String(call_id.to_string()),
        );
        request_meta.insert(
            MCP_TOOL_CODEX_APPS_META_KEY.to_string(),
            serde_json::Value::Object(codex_apps_meta),
        );
    }
    if let Some(plugin_id) = metadata.and_then(|metadata| metadata.plugin_id.as_ref()) {
        request_meta.insert(
            MCP_TOOL_PLUGIN_ID_META_KEY.to_string(),
            serde_json::Value::String(plugin_id.clone()),
        );
    }

    (!request_meta.is_empty()).then_some(serde_json::Value::Object(request_meta))
}

#[derive(Clone, Copy)]
struct McpToolApprovalPromptOptions {
    allow_session_remember: bool,
    allow_persistent_approval: bool,
}

struct McpToolApprovalElicitationRequest<'a> {
    server: &'a str,
    metadata: Option<&'a McpToolApprovalMetadata>,
    tool_params: Option<&'a serde_json::Value>,
    tool_params_display: Option<&'a [RenderedMcpToolApprovalParam]>,
    question: RequestUserInputQuestion,
    message_override: Option<&'a str>,
    prompt_options: McpToolApprovalPromptOptions,
}

pub(crate) const MCP_TOOL_APPROVAL_QUESTION_ID_PREFIX: &str = "mcp_tool_call_approval";
pub(crate) const MCP_TOOL_APPROVAL_ACCEPT: &str = "Allow";
pub(crate) const MCP_TOOL_APPROVAL_ACCEPT_FOR_SESSION: &str = "Allow for this session";
const MCP_TOOL_APPROVAL_ACCEPT_AND_REMEMBER: &str = "Allow and don't ask me again";
const MCP_TOOL_APPROVAL_CANCEL: &str = "Cancel";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct McpToolApprovalKey {
    authority: String,
    server: String,
    connector_id: Option<String>,
    tool_name: String,
}

impl McpToolApprovalKey {
    // Keep durable consent in the existing per-tool policy map, under an exact
    // authority-bound key instead of changing the tool's unqualified policy.
    fn policy_key(&self) -> String {
        #[expect(
            clippy::expect_used,
            reason = "Approval keys derive Serialize over String and Option<String>; preserve durable consent hash bytes"
        )]
        let bytes = serde_json::to_vec(self).expect("approval keys are serializable");
        format!(
            "__codex_approval_{}",
            hex::encode(sha2::Sha256::digest(bytes))
        )
    }
}

fn scoped_mcp_approval_is_persisted(
    config: &Config,
    manager: &McpConnectionManager,
    key: &McpToolApprovalKey,
) -> bool {
    let policy_key = key.policy_key();
    if key.server != CODEX_APPS_MCP_SERVER_NAME {
        return manager.has_scoped_tool_approval(&key.server, &policy_key);
    }
    let Some(connector_id) = key.connector_id.as_ref() else {
        return false;
    };
    config
        .config_layer_stack
        .effective_config()
        .get("apps")
        .and_then(|apps| apps.get(connector_id))
        .and_then(|app| app.get("tools"))
        .and_then(|tools| tools.get(policy_key.as_str()))
        .and_then(|tool| tool.get("approval_mode"))
        .and_then(toml::Value::as_str)
        == Some("approve")
}

fn mcp_tool_approval_prompt_options(
    session_approval_key: Option<&McpToolApprovalKey>,
    persistent_approval_key: Option<&McpToolApprovalKey>,
    tool_call_mcp_elicitation_enabled: bool,
) -> McpToolApprovalPromptOptions {
    McpToolApprovalPromptOptions {
        allow_session_remember: session_approval_key.is_some(),
        allow_persistent_approval: tool_call_mcp_elicitation_enabled
            && persistent_approval_key.is_some(),
    }
}

async fn maybe_request_mcp_tool_approval(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    call_id: &str,
    invocation: &McpInvocation,
    hook_tool_name: &HookToolName,
    metadata: Option<&McpToolApprovalMetadata>,
    approval_mode: AppToolApproval,
) -> Option<McpToolApprovalDecision> {
    let turn_context = &step_context.turn;
    let manager = step_context.mcp.manager();

    if mcp_permission_prompt_is_auto_approved(
        turn_context.approval_policy.value(),
        &turn_context.permission_profile(),
        McpPermissionPromptAutoApproveContext {
            tool_approval_mode: Some(approval_mode),
        },
    ) {
        return None;
    }

    let session_approval_key = session_mcp_tool_approval_key(invocation, metadata, approval_mode);
    let persistent_approval_key = if manager.is_selected_plugin_mcp_server(&invocation.server) {
        None
    } else {
        persistent_mcp_tool_approval_key(invocation, metadata, approval_mode)
    };
    if let Some(key) = session_approval_key.as_ref()
        && (mcp_tool_approval_is_remembered(sess, key).await
            || (persistent_approval_key.is_some()
                && scoped_mcp_approval_is_persisted(&turn_context.config, manager, key)))
    {
        return Some(McpToolApprovalDecision::Accept);
    }

    match run_permission_request_hooks(
        sess,
        turn_context,
        call_id,
        PermissionRequestPayload {
            tool_name: hook_tool_name.clone(),
            tool_input: invocation
                .arguments
                .clone()
                .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
        },
        /*tool_cwd*/ None,
    )
    .await
    {
        Some(PermissionRequestDecision::Allow) => {
            return Some(McpToolApprovalDecision::Accept);
        }
        Some(PermissionRequestDecision::Deny { message }) => {
            return Some(McpToolApprovalDecision::Decline {
                message: Some(message),
            });
        }
        None => {}
    }

    let tool_call_mcp_elicitation_enabled = turn_context
        .config
        .features
        .enabled(Feature::ToolCallMcpElicitation);

    let prompt_options = mcp_tool_approval_prompt_options(
        session_approval_key.as_ref(),
        persistent_approval_key.as_ref(),
        tool_call_mcp_elicitation_enabled,
    );
    let question_id = format!("{MCP_TOOL_APPROVAL_QUESTION_ID_PREFIX}_{call_id}");
    let rendered_template = render_mcp_tool_approval_template(
        &invocation.server,
        metadata.and_then(|metadata| metadata.connector_id.as_deref()),
        metadata.and_then(|metadata| metadata.connector_name.as_deref()),
        metadata.and_then(|metadata| metadata.tool_title.as_deref()),
        invocation.arguments.as_ref(),
    );
    let tool_params_display = rendered_template
        .as_ref()
        .map(|rendered_template| rendered_template.tool_params_display.clone())
        .or_else(|| build_mcp_tool_approval_display_params(invocation.arguments.as_ref()));
    let question = build_mcp_tool_approval_question(
        question_id.clone(),
        &invocation.server,
        &invocation.tool,
        metadata.and_then(|metadata| metadata.connector_name.as_deref()),
        prompt_options,
        rendered_template
            .as_ref()
            .map(|rendered_template| rendered_template.question.as_str()),
    );
    if tool_call_mcp_elicitation_enabled {
        let request_id = rmcp::model::RequestId::String(
            format!("{MCP_TOOL_APPROVAL_QUESTION_ID_PREFIX}_{call_id}").into(),
        );
        let request =
            build_mcp_tool_approval_elicitation_request(McpToolApprovalElicitationRequest {
                server: &invocation.server,
                metadata,
                tool_params: rendered_template
                    .as_ref()
                    .and_then(|rendered_template| rendered_template.tool_params.as_ref())
                    .or(invocation.arguments.as_ref()),
                tool_params_display: tool_params_display.as_deref(),
                question,
                message_override: rendered_template
                    .as_ref()
                    .map(|rendered_template| rendered_template.question.as_str()),
                prompt_options,
            });
        let decision = parse_mcp_tool_approval_elicitation_response(
            sess.request_mcp_server_elicitation(
                turn_context.as_ref(),
                invocation.server.clone(),
                request_id,
                request,
            )
            .await
            .response,
            &question_id,
        );
        let decision = normalize_approval_decision_for_mode(decision, approval_mode);
        apply_mcp_tool_approval_decision(
            sess,
            turn_context,
            &decision,
            session_approval_key,
            persistent_approval_key,
        )
        .await;
        return Some(decision);
    }

    let args = RequestUserInputArgs {
        questions: vec![question],
        auto_resolution_ms: None,
    };
    let response = sess
        .request_user_input(turn_context.as_ref(), call_id.to_string(), args)
        .await;
    let decision = normalize_approval_decision_for_mode(
        parse_mcp_tool_approval_response(response, &question_id),
        approval_mode,
    );
    apply_mcp_tool_approval_decision(
        sess,
        turn_context,
        &decision,
        session_approval_key,
        persistent_approval_key,
    )
    .await;
    Some(decision)
}

fn session_mcp_tool_approval_key(
    invocation: &McpInvocation,
    metadata: Option<&McpToolApprovalMetadata>,
    approval_mode: AppToolApproval,
) -> Option<McpToolApprovalKey> {
    if approval_mode != AppToolApproval::Auto {
        return None;
    }

    let connector_id = metadata.and_then(|metadata| metadata.connector_id.clone());
    if invocation.server == CODEX_APPS_MCP_SERVER_NAME && connector_id.is_none() {
        return None;
    }

    Some(McpToolApprovalKey {
        authority: metadata?.authority.clone()?,
        server: invocation.server.clone(),
        connector_id,
        tool_name: invocation.tool.clone(),
    })
}

fn persistent_mcp_tool_approval_key(
    invocation: &McpInvocation,
    metadata: Option<&McpToolApprovalMetadata>,
    approval_mode: AppToolApproval,
) -> Option<McpToolApprovalKey> {
    if !metadata?.persistent_authority {
        return None;
    }
    session_mcp_tool_approval_key(invocation, metadata, approval_mode)
}

async fn mcp_tool_metadata_from_tool_info(
    sess: &Session,
    manager: &McpConnectionManager,
    tool_info: &ToolInfo,
) -> McpToolApprovalMetadata {
    let server = tool_info.server_name.as_str();
    let plugin_id = manager
        .plugin_id_for_mcp_server_name(server)
        .map(str::to_string);
    let connector_description = (server == CODEX_APPS_MCP_SERVER_NAME)
        .then(|| tool_info.namespace_description.clone())
        .flatten();

    let codex_apps_meta = tool_info
        .tool
        .meta
        .as_ref()
        .and_then(|meta| meta.get(MCP_TOOL_CODEX_APPS_META_KEY))
        .and_then(serde_json::Value::as_object)
        .cloned();

    let auth = sess.services.auth_manager.auth().await;
    let account = auth
        .as_ref()
        .and_then(codex_login::CodexAuth::get_account_id);
    let user = auth
        .as_ref()
        .and_then(codex_login::CodexAuth::get_chatgpt_user_id);
    let authority = manager
        .approval_authority(server)
        .map(|(provider, persistent)| {
            let contract = serde_json::json!({
                "provider": provider,
                "account": account,
                "user": user,
                "tool": tool_info.tool,
                "connector": tool_info.connector_id,
            });
            let canonical = codex_config::schema::canonicalize(&contract).to_string();
            (
                hex::encode(sha2::Sha256::digest(canonical.as_bytes())),
                persistent && account.is_some(),
            )
        });
    McpToolApprovalMetadata {
        persistent_authority: authority
            .as_ref()
            .is_some_and(|(_, persistent)| *persistent),
        authority: authority.map(|(identity, _)| identity),
        annotations: tool_info.tool.annotations.clone(),
        connector_id: tool_info.connector_id.clone(),
        link_id: tool_info
            .tool
            .meta
            .as_ref()
            .and_then(|meta| meta.get(MCP_TOOL_LINK_ID_META_KEY))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        connector_name: tool_info.connector_name.clone(),
        connector_description,
        plugin_id,
        tool_title: tool_info.tool.title.clone(),
        tool_description: tool_info
            .tool
            .description
            .clone()
            .map(std::borrow::Cow::into_owned),
        mcp_app_resource_uri: get_mcp_app_resource_uri(tool_info.tool.meta.as_deref()),
        template_id: codex_apps_meta
            .as_ref()
            .and_then(|meta| meta.get(MCP_TOOL_TEMPLATE_ID_META_KEY))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        codex_apps_meta,
        // Disallow custom MCPs from uploading files via fileParams.
        openai_file_input_params: openai_file_input_params_for_server(
            server,
            tool_info.tool.meta.as_deref(),
        ),
    }
}

fn openai_file_input_params_for_server(
    server: &str,
    meta: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<Vec<String>> {
    (server == CODEX_APPS_MCP_SERVER_NAME)
        .then_some(declared_openai_file_input_param_names(meta))
        .filter(|params| !params.is_empty())
}

fn get_mcp_app_resource_uri(
    meta: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    meta.and_then(|meta| {
        meta.get("ui")
            .and_then(serde_json::Value::as_object)
            .and_then(|ui| ui.get("resourceUri"))
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                meta.get(MCP_TOOL_UI_RESOURCE_URI_META_KEY)
                    .and_then(serde_json::Value::as_str)
            })
            .or_else(|| {
                meta.get(MCP_TOOL_OPENAI_OUTPUT_TEMPLATE_META_KEY)
                    .and_then(serde_json::Value::as_str)
            })
            .map(str::to_string)
    })
}

fn build_mcp_tool_approval_question(
    question_id: String,
    server: &str,
    tool_name: &str,
    connector_name: Option<&str>,
    prompt_options: McpToolApprovalPromptOptions,
    question_override: Option<&str>,
) -> RequestUserInputQuestion {
    let question = question_override
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            build_mcp_tool_approval_fallback_message(server, tool_name, connector_name)
        });
    let question = format!("{}?", question.trim_end_matches('?'));

    let mut options = vec![RequestUserInputQuestionOption {
        label: MCP_TOOL_APPROVAL_ACCEPT.to_string(),
        description: "Run the tool and continue.".to_string(),
    }];
    if prompt_options.allow_session_remember {
        options.push(RequestUserInputQuestionOption {
            label: MCP_TOOL_APPROVAL_ACCEPT_FOR_SESSION.to_string(),
            description: "Run the tool and remember this choice for this session.".to_string(),
        });
    }
    if prompt_options.allow_persistent_approval {
        options.push(RequestUserInputQuestionOption {
            label: MCP_TOOL_APPROVAL_ACCEPT_AND_REMEMBER.to_string(),
            description: "Run the tool and remember this choice for future tool calls.".to_string(),
        });
    }
    options.push(RequestUserInputQuestionOption {
        label: MCP_TOOL_APPROVAL_CANCEL.to_string(),
        description: "Cancel this tool call.".to_string(),
    });

    RequestUserInputQuestion {
        id: question_id,
        header: "Approve app tool call?".to_string(),
        question,
        is_other: false,
        is_secret: false,
        options: Some(options),
    }
}

fn build_mcp_tool_approval_fallback_message(
    server: &str,
    tool_name: &str,
    connector_name: Option<&str>,
) -> String {
    let actor = connector_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            if server == CODEX_APPS_MCP_SERVER_NAME {
                "this app".to_string()
            } else {
                format!("the {server} MCP server")
            }
        });
    format!("Allow {actor} to run tool \"{tool_name}\"?")
}

fn build_mcp_tool_approval_elicitation_request(
    request: McpToolApprovalElicitationRequest<'_>,
) -> ElicitationRequest {
    let message = request
        .message_override
        .map(ToString::to_string)
        .unwrap_or_else(|| request.question.question.clone());

    ElicitationRequest::Form {
        meta: build_mcp_tool_approval_elicitation_meta(
            request.server,
            request.metadata,
            request.tool_params,
            request.tool_params_display,
            request.prompt_options,
        ),
        message,
        requested_schema: serde_json::json!({
            "type": "object",
            "properties": {},
        }),
    }
}

fn build_mcp_tool_approval_elicitation_meta(
    server: &str,
    metadata: Option<&McpToolApprovalMetadata>,
    tool_params: Option<&serde_json::Value>,
    tool_params_display: Option<&[RenderedMcpToolApprovalParam]>,
    prompt_options: McpToolApprovalPromptOptions,
) -> Option<serde_json::Value> {
    let mut meta = serde_json::Map::new();
    meta.insert(
        MCP_TOOL_APPROVAL_KIND_KEY.to_string(),
        serde_json::Value::String(MCP_TOOL_APPROVAL_KIND_MCP_TOOL_CALL.to_string()),
    );
    match (
        prompt_options.allow_session_remember,
        prompt_options.allow_persistent_approval,
    ) {
        (true, true) => {
            meta.insert(
                MCP_TOOL_APPROVAL_PERSIST_KEY.to_string(),
                serde_json::json!([
                    MCP_TOOL_APPROVAL_PERSIST_SESSION,
                    MCP_TOOL_APPROVAL_PERSIST_ALWAYS,
                ]),
            );
        }
        (true, false) => {
            meta.insert(
                MCP_TOOL_APPROVAL_PERSIST_KEY.to_string(),
                serde_json::Value::String(MCP_TOOL_APPROVAL_PERSIST_SESSION.to_string()),
            );
        }
        (false, true) => {
            meta.insert(
                MCP_TOOL_APPROVAL_PERSIST_KEY.to_string(),
                serde_json::Value::String(MCP_TOOL_APPROVAL_PERSIST_ALWAYS.to_string()),
            );
        }
        (false, false) => {}
    }
    if let Some(metadata) = metadata {
        if let Some(tool_title) = metadata.tool_title.as_ref() {
            meta.insert(
                MCP_TOOL_APPROVAL_TOOL_TITLE_KEY.to_string(),
                serde_json::Value::String(tool_title.clone()),
            );
        }
        if let Some(tool_description) = metadata.tool_description.as_ref() {
            meta.insert(
                MCP_TOOL_APPROVAL_TOOL_DESCRIPTION_KEY.to_string(),
                serde_json::Value::String(tool_description.clone()),
            );
        }
        if server == CODEX_APPS_MCP_SERVER_NAME
            && (metadata.connector_id.is_some()
                || metadata.connector_name.is_some()
                || metadata.connector_description.is_some())
        {
            meta.insert(
                MCP_TOOL_APPROVAL_SOURCE_KEY.to_string(),
                serde_json::Value::String(MCP_TOOL_APPROVAL_SOURCE_CONNECTOR.to_string()),
            );
            if let Some(connector_id) = metadata.connector_id.as_deref() {
                meta.insert(
                    MCP_TOOL_APPROVAL_CONNECTOR_ID_KEY.to_string(),
                    serde_json::Value::String(connector_id.to_string()),
                );
            }
            if let Some(connector_name) = metadata.connector_name.as_ref() {
                meta.insert(
                    MCP_TOOL_APPROVAL_CONNECTOR_NAME_KEY.to_string(),
                    serde_json::Value::String(connector_name.clone()),
                );
            }
            if let Some(connector_description) = metadata.connector_description.as_ref() {
                meta.insert(
                    MCP_TOOL_APPROVAL_CONNECTOR_DESCRIPTION_KEY.to_string(),
                    serde_json::Value::String(connector_description.clone()),
                );
            }
        }
    }
    if let Some(tool_params) = tool_params {
        meta.insert(
            MCP_TOOL_APPROVAL_TOOL_PARAMS_KEY.to_string(),
            tool_params.clone(),
        );
    }
    if let Some(tool_params_display) = tool_params_display
        && let Ok(tool_params_display) = serde_json::to_value(tool_params_display)
    {
        meta.insert(
            MCP_TOOL_APPROVAL_TOOL_PARAMS_DISPLAY_KEY.to_string(),
            tool_params_display,
        );
    }
    (!meta.is_empty()).then_some(serde_json::Value::Object(meta))
}

fn build_mcp_tool_approval_display_params(
    tool_params: Option<&serde_json::Value>,
) -> Option<Vec<crate::mcp_tool_approval_templates::RenderedMcpToolApprovalParam>> {
    let tool_params = tool_params?.as_object()?;
    let mut display_params = tool_params
        .iter()
        .map(
            |(name, value)| crate::mcp_tool_approval_templates::RenderedMcpToolApprovalParam {
                name: name.clone(),
                value: value.clone(),
                display_name: name.clone(),
            },
        )
        .collect::<Vec<_>>();
    display_params.sort_by(|left, right| left.name.cmp(&right.name));
    Some(display_params)
}

fn parse_mcp_tool_approval_elicitation_response(
    response: Option<ElicitationResponse>,
    question_id: &str,
) -> McpToolApprovalDecision {
    let Some(response) = response else {
        return McpToolApprovalDecision::Cancel;
    };
    match response.action {
        ElicitationAction::Accept => {
            match response
                .meta
                .as_ref()
                .and_then(serde_json::Value::as_object)
                .and_then(|meta| meta.get(MCP_TOOL_APPROVAL_PERSIST_KEY))
                .and_then(serde_json::Value::as_str)
            {
                Some(MCP_TOOL_APPROVAL_PERSIST_SESSION) => {
                    return McpToolApprovalDecision::AcceptForSession;
                }
                Some(MCP_TOOL_APPROVAL_PERSIST_ALWAYS) => {
                    return McpToolApprovalDecision::AcceptAndRemember;
                }
                _ => {}
            }

            match parse_mcp_tool_approval_response(
                request_user_input_response_from_elicitation_content(response.content),
                question_id,
            ) {
                McpToolApprovalDecision::Cancel => McpToolApprovalDecision::Accept,
                decision => decision,
            }
        }
        ElicitationAction::Decline => McpToolApprovalDecision::Decline { message: None },
        ElicitationAction::Cancel => McpToolApprovalDecision::Cancel,
        _ => McpToolApprovalDecision::Cancel,
    }
}

fn request_user_input_response_from_elicitation_content(
    content: Option<serde_json::Value>,
) -> Option<RequestUserInputResponse> {
    let Some(content) = content else {
        return Some(RequestUserInputResponse {
            disposition: None,
            answers: std::collections::HashMap::new(),
            interrupted: false,
        });
    };
    let content = content.as_object()?;
    let answers = content
        .iter()
        .filter_map(|(question_id, value)| {
            let answers = match value {
                serde_json::Value::String(answer) => vec![answer.clone()],
                serde_json::Value::Array(values) => values
                    .iter()
                    .filter_map(|value| value.as_str().map(ToString::to_string))
                    .collect(),
                _ => return None,
            };
            Some((
                question_id.clone(),
                RequestUserInputAnswer {
                    answers,
                    selected_option_index: None,
                },
            ))
        })
        .collect();

    Some(RequestUserInputResponse {
        disposition: None,
        answers,
        interrupted: false,
    })
}

fn parse_mcp_tool_approval_response(
    response: Option<RequestUserInputResponse>,
    question_id: &str,
) -> McpToolApprovalDecision {
    let Some(response) = response else {
        return McpToolApprovalDecision::Cancel;
    };
    if response.interrupted
        || response.disposition.as_ref().is_some_and(|disposition| {
            *disposition
                != codex_protocol::request_user_input::RequestUserInputDisposition::Answered
        })
    {
        return McpToolApprovalDecision::Cancel;
    }
    let answers = response
        .answers
        .get(question_id)
        .map(|answer| answer.answers.as_slice());
    let Some(answers) = answers else {
        return McpToolApprovalDecision::Cancel;
    };
    if answers
        .iter()
        .any(|answer| answer == MCP_TOOL_APPROVAL_ACCEPT_FOR_SESSION)
    {
        McpToolApprovalDecision::AcceptForSession
    } else if answers
        .iter()
        .any(|answer| answer == MCP_TOOL_APPROVAL_ACCEPT_AND_REMEMBER)
    {
        McpToolApprovalDecision::AcceptAndRemember
    } else if answers
        .iter()
        .any(|answer| answer == MCP_TOOL_APPROVAL_ACCEPT)
    {
        McpToolApprovalDecision::Accept
    } else {
        McpToolApprovalDecision::Cancel
    }
}

fn normalize_approval_decision_for_mode(
    decision: McpToolApprovalDecision,
    approval_mode: AppToolApproval,
) -> McpToolApprovalDecision {
    if matches!(
        approval_mode,
        AppToolApproval::Prompt | AppToolApproval::Writes
    ) && matches!(
        decision,
        McpToolApprovalDecision::AcceptForSession | McpToolApprovalDecision::AcceptAndRemember
    ) {
        McpToolApprovalDecision::Accept
    } else {
        decision
    }
}

async fn mcp_tool_approval_is_remembered(sess: &Session, key: &McpToolApprovalKey) -> bool {
    let store = sess.services.tool_approvals.lock().await;
    matches!(
        store.get(&key.tool_name, key),
        Some(ReviewDecision::ApprovedForSession)
    )
}

async fn remember_mcp_tool_approval(sess: &Session, key: McpToolApprovalKey) {
    let mut store = sess.services.tool_approvals.lock().await;
    let tool_name = key.tool_name.clone();
    store.put(&tool_name, key, ReviewDecision::ApprovedForSession);
}

async fn apply_mcp_tool_approval_decision(
    sess: &Session,
    turn_context: &TurnContext,
    decision: &McpToolApprovalDecision,
    session_approval_key: Option<McpToolApprovalKey>,
    persistent_approval_key: Option<McpToolApprovalKey>,
) {
    match decision {
        McpToolApprovalDecision::AcceptForSession => {
            if let Some(key) = session_approval_key {
                remember_mcp_tool_approval(sess, key).await;
            }
        }
        McpToolApprovalDecision::AcceptAndRemember => {
            if let Some(key) = persistent_approval_key {
                maybe_persist_mcp_tool_approval(sess, turn_context, key).await;
            } else if let Some(key) = session_approval_key {
                remember_mcp_tool_approval(sess, key).await;
            }
        }
        McpToolApprovalDecision::Accept
        | McpToolApprovalDecision::Decline { .. }
        | McpToolApprovalDecision::Cancel => {}
    }
}

async fn maybe_persist_mcp_tool_approval(
    sess: &Session,
    turn_context: &TurnContext,
    key: McpToolApprovalKey,
) {
    let tool_name = key.tool_name.clone();
    let policy_key = key.policy_key();

    let persist_result = if key.server == CODEX_APPS_MCP_SERVER_NAME {
        let Some(connector_id) = key.connector_id.clone() else {
            remember_mcp_tool_approval(sess, key).await;
            return;
        };
        persist_codex_app_tool_approval(&turn_context.config, &connector_id, &policy_key).await
    } else {
        persist_non_app_mcp_tool_approval(sess, &turn_context.config, &key.server, &policy_key)
            .await
    };

    if let Err(err) = persist_result {
        error!(
            error = %err,
            server = key.server,
            tool_name,
            "failed to persist MCP tool approval"
        );
        sess.send_event(
            turn_context,
            codex_protocol::protocol::EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                message: format!(
                    "Could not save approval for MCP tool `{}/{}`: {err}. Approval applies only to this session.",
                    key.server, key.tool_name,
                ),
            }),
        )
        .await;
        remember_mcp_tool_approval(sess, key).await;
        return;
    }

    sess.reload_user_config_layer().await;
    remember_mcp_tool_approval(sess, key).await;
}

async fn persist_codex_app_tool_approval(
    config: &Config,
    connector_id: &str,
    tool_name: &str,
) -> anyhow::Result<()> {
    ConfigEditsBuilder::for_config(config)
        .with_edits([ConfigEdit::SetPath {
            segments: vec![
                "apps".to_string(),
                connector_id.to_string(),
                "tools".to_string(),
                tool_name.to_string(),
                "approval_mode".to_string(),
            ],
            value: value("approve"),
        }])
        .apply()
        .await
}

async fn persist_non_app_mcp_tool_approval(
    sess: &Session,
    config: &Config,
    server: &str,
    tool_name: &str,
) -> anyhow::Result<()> {
    if let Some(config_edits_builder) = custom_mcp_tool_approval_config_builder(config, server)? {
        return persist_custom_mcp_tool_approval_with(config_edits_builder, server, tool_name)
            .await;
    }

    let plugin_config_name = sess
        .services
        .plugins_manager
        .plugins_for_config(&config.plugins_config_input())
        .await
        .plugins()
        .iter()
        .filter(|plugin| plugin.is_active())
        .find(|plugin| plugin.mcp_servers.contains_key(server))
        .map(|plugin| plugin.config_name.clone());

    if let Some(plugin_config_name) = plugin_config_name {
        return ConfigEditsBuilder::for_config(config)
            .with_edits([ConfigEdit::SetPath {
                segments: vec![
                    "plugins".to_string(),
                    plugin_config_name,
                    "mcp_servers".to_string(),
                    server.to_string(),
                    "tools".to_string(),
                    tool_name.to_string(),
                    "approval_mode".to_string(),
                ],
                value: value("approve"),
            }])
            .apply()
            .await;
    }

    anyhow::bail!("MCP server `{server}` is not configured in config.toml or an enabled plugin")
}

fn custom_mcp_tool_approval_config_builder(
    config: &Config,
    server: &str,
) -> anyhow::Result<Option<ConfigEditsBuilder>> {
    if let Some(project_config_folder) = project_mcp_tool_approval_config_folder(config, server) {
        return Ok(Some(ConfigEditsBuilder::new(&project_config_folder)));
    }

    Ok(user_mcp_server_is_configured(config, server)?
        .then(|| ConfigEditsBuilder::for_config(config)))
}

async fn persist_custom_mcp_tool_approval_with(
    config_edits_builder: ConfigEditsBuilder,
    server: &str,
    tool_name: &str,
) -> anyhow::Result<()> {
    config_edits_builder
        .with_edits([ConfigEdit::SetPath {
            segments: vec![
                "mcp_servers".to_string(),
                server.to_string(),
                "tools".to_string(),
                tool_name.to_string(),
                "approval_mode".to_string(),
            ],
            value: value("approve"),
        }])
        .apply()
        .await
}

fn user_mcp_server_is_configured(config: &Config, server: &str) -> anyhow::Result<bool> {
    let Some(mcp_servers_toml) = config
        .config_layer_stack
        .effective_user_config()
        .as_ref()
        .and_then(|user_config| user_config.get("mcp_servers"))
        .cloned()
    else {
        return Ok(false);
    };
    let servers =
        HashMap::<String, codex_config::types::McpServerConfig>::deserialize(mcp_servers_toml)?;
    Ok(servers.contains_key(server))
}

fn project_mcp_tool_approval_config_folder(
    config: &Config,
    server: &str,
) -> Option<AbsolutePathBuf> {
    config
        .config_layer_stack
        .layers_high_to_low()
        .into_iter()
        .find_map(|layer| {
            if !matches!(layer.name, ConfigLayerSource::Project { .. }) {
                return None;
            }

            let servers = layer
                .config
                .as_table()
                .and_then(|table| table.get("mcp_servers"))
                // A project can override only tool approval policy while the
                // transport configuration comes from a lower-precedence layer.
                .and_then(toml::Value::as_table)?;
            if servers.contains_key(server) {
                layer.config_folder()
            } else {
                None
            }
        })
}

async fn notify_mcp_tool_call_skip(
    sess: &Session,
    turn_context: &TurnContext,
    call_id: &str,
    invocation: McpInvocation,
    item_metadata: McpToolCallItemMetadata,
    message: String,
) -> Result<CallToolResult, String> {
    notify_mcp_tool_call_started(
        sess,
        turn_context,
        call_id,
        invocation.clone(),
        item_metadata.clone(),
    )
    .await;

    notify_mcp_tool_call_completed(
        sess,
        turn_context,
        call_id,
        invocation,
        item_metadata,
        Duration::ZERO,
        truncate_mcp_tool_result_for_event(&Err(message.clone())),
    )
    .await;
    Err(message)
}
