mod approval;
mod events;

use events::notify_mcp_tool_call_completed;
use events::notify_mcp_tool_call_skip;
use events::notify_mcp_tool_call_started;
use events::truncate_mcp_tool_result_for_event;

use approval::McpToolApprovalDecision;
use approval::maybe_request_mcp_tool_approval;

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::tools::hook_names::HookToolName;
use crate::turn_metadata::McpTurnMetadataContext;
use codex_mcp::McpConnectionManager;
use codex_mcp::McpOutputContractError;
use codex_mcp::mcp_tool_contract_matches;
use codex_mcp::SandboxState;
use codex_mcp::ToolInfo;
use codex_mcp::tool_is_model_visible;
use codex_protocol::approvals::ElicitationReplyFailure;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::mcp::with_tool_call_progress_token_meta;
use codex_protocol::mcp::with_tool_call_thread_id_meta;
use codex_protocol::protocol::McpInvocation;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_rmcp_client::is_timeout_error;
use codex_rmcp_client::is_transport_failure;
use codex_utils_path_uri::PathUri;
use serde_json::Value as JsonValue;
use sha2::Digest;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::Span;
use tracing::field::Empty;

mod telemetry;

use telemetry::McpCallMetricOutcome;
use telemetry::emit_mcp_call_metrics;
use telemetry::mcp_call_metric_outcome;
use telemetry::record_mcp_result_span_telemetry;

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
    if cancellation_token.is_cancelled() {
        return HandledMcpToolCall {
            result: CallToolResult::from_error_text(
                MCP_TOOL_CALL_NOT_DISPATCHED_MESSAGE.to_string(),
            ),
            failure: Some(failure_receipt(McpFailure::not_admitted(
                ToolFailureCode::Cancelled,
                "cancelled_before_dispatch",
            ))),
            tool_input: arguments,
        };
    }
    let live_tool_info = manager.tool_info(&sampled_server, &sampled_tool_name).await;
    let Some(live_tool_info) = live_tool_info.filter(tool_is_model_visible) else {
        let invocation = McpInvocation {
            server: sampled_server.clone(),
            tool: sampled_tool_name.clone(),
            arguments: Some(arguments.clone()),
        };
        let result = notify_mcp_tool_call_skip(
            sess.as_ref(),
            turn_context.as_ref(),
            &call_id,
            invocation,
            McpToolCallItemMetadata::from_tool_metadata(None),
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
            /*duration*/ None,
        );
        return HandledMcpToolCall {
            result: CallToolResult::from_result(result),
            failure: Some(failure_receipt(McpFailure::not_admitted(
                ToolFailureCode::StaleInput,
                "catalog_unavailable",
            ))),
            tool_input: arguments,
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
                tool_input: arguments,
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
        arguments: Some(arguments),
    };
    let item_metadata = McpToolCallItemMetadata::from_tool_metadata(metadata.as_ref());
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
        let approval_mode = manager.tool_approval_mode(&server, &tool_name);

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
                | McpToolApprovalDecision::AcceptForSession => {}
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
                        "MCP tool approval was cancelled".to_string(),
                        fallback_tool_input(),
                        McpFailure::not_admitted(ToolFailureCode::Cancelled, "approval_cancelled"),
                    );
                }
                McpToolApprovalDecision::NoDecision(failure) => {
                    let (message, reason) = match failure {
                        ElicitationReplyFailure::ClientUnavailable => (
                            "MCP tool approval could not reach an authorized client",
                            "approval_client_unavailable",
                        ),
                        ElicitationReplyFailure::MissingResponse => (
                            "MCP tool approval did not receive a client response",
                            "approval_missing_response",
                        ),
                        ElicitationReplyFailure::InvalidResponse => (
                            "MCP tool approval received an invalid client response",
                            "approval_invalid_response",
                        ),
                    };
                    return McpToolCallOutcome::skipped(
                        message.to_string(),
                        fallback_tool_input(),
                        McpFailure::not_admitted(ToolFailureCode::RequiredOperationBlocked, reason),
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

    let metric_outcome = mcp_call_metric_outcome(&outcome.result);
    emit_mcp_call_metrics(
        turn_context.as_ref(),
        &metric_outcome,
        &server,
        &tool_name,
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
}

#[derive(Clone, Copy)]
enum McpFailureState {
    NotAdmitted,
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
        Self {
            code,
            phase,
            state: McpFailureState::NotAdmitted,
        }
    }

    fn into_tool_failure(self, owner_call_id: &str, server: &str, tool: &str) -> ToolFailure {
        let (mut failure, dispatch) = match self.state {
            McpFailureState::NotAdmitted => {
                let mut failure = ToolFailure::no_effects(self.code, "MCP tools/call was not dispatched.");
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
}

impl McpToolCallOutcome {
    fn skipped(message: String, tool_input: JsonValue, failure: McpFailure) -> Self {
        Self {
            result: Err(message),
            failure: Some(failure),
            tool_input,
            duration: Duration::ZERO,
            metric_duration: None,
        }
    }

    fn cancelled(
        tool_input: JsonValue,
        duration: Duration,
        dispatched: bool,
    ) -> Self {
        let failure = if dispatched {
            McpFailure {
                code: ToolFailureCode::Cancelled,
                phase: "cancelled_after_dispatch_attempt",
                state: McpFailureState::DispatchAttempted,
            }
        } else {
            McpFailure::not_admitted(ToolFailureCode::Cancelled, "cancelled_before_dispatch")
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
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct McpToolCallItemMetadata {
    mcp_app_resource_uri: Option<String>,
    plugin_id: Option<String>,
}

impl McpToolCallItemMetadata {
    fn from_tool_metadata(metadata: Option<&McpToolApprovalMetadata>) -> Self {
        Self {
            mcp_app_resource_uri: metadata.and_then(|metadata| metadata.mcp_app_resource_uri.clone()),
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
    let tool_input = arguments_value
        .clone()
        .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new()));
    let span = mcp_tool_call_span(
        sess,
        turn_context,
        McpToolCallSpanFields {
            server_name: server,
            tool_name,
            call_id,
        },
    );
    let (result, failure) = execute_mcp_tool_call(
        sess,
        step_context,
        call_id,
        invocation,
        tool_info,
        metadata,
        observation,
    )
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
    }
}

fn mcp_tool_call_span(
    session: &Session,
    turn_context: &TurnContext,
    fields: McpToolCallSpanFields<'_>,
) -> Span {
    tracing::info_span!(
        "mcp.tools.call",
        otel.kind = "client",
        rpc.system = "jsonrpc",
        rpc.method = "tools/call",
        mcp.server.name = fields.server_name,
        mcp.transport = "stdio",
        tool.name = fields.tool_name,
        tool.call_id = fields.call_id,
        conversation.id = %session.thread_id,
        session.id = %session.thread_id,
        turn.id = turn_context.sub_id.as_str(),
        codex.mcp.target.id = Empty,
        codex.mcp.server_user_flow.triggered = Empty,
        error.type = Empty,
        codex.mcp.error.code = Empty,
    )
}

struct McpToolCallSpanFields<'a> {
    server_name: &'a str,
    tool_name: &'a str,
    call_id: &'a str,
}

async fn execute_mcp_tool_call(
    sess: &Session,
    step_context: &StepContext,
    call_id: &str,
    invocation: &McpInvocation,
    tool_info: &ToolInfo,
    metadata: Option<&McpToolApprovalMetadata>,
    observation: &McpDispatchObservation,
) -> (Result<CallToolResult, String>, Option<McpFailure>) {
    let dispatched = &observation.attempted;
    let turn_context = step_context.turn.as_ref();
    let tool_execution_timing_guard = turn_context.turn_timing_state.begin_tool_execution();
    let request_meta =
        build_mcp_tool_call_request_meta(turn_context, metadata);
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
                Some(McpFailure::not_admitted(ToolFailureCode::Failed, "request_metadata")),
            );
        }
    };
    let request_meta =
        with_tool_call_progress_token_meta(request_meta, turn_context.sub_id.as_str(), call_id);
    let on_dispatch = || turn_context.record_dispatched_mcp_server(&invocation.server);
    let result = manager
        .call_tool_with_contract_observing_dispatch(
            tool_info,
            invocation.arguments.clone(),
            request_meta,
            dispatched,
            &on_dispatch,
        )
        .await;
    drop(tool_execution_timing_guard);
    let result = match result {
        Ok(result) => result,
        Err(error) => match error.downcast::<McpOutputContractError>() {
            Ok(error) => {
                let mut failure = CallToolResult::from_error_text(format!(
                    "{error}. The following server content is unvalidated."
                ));
                failure.content.extend(error.into_unvalidated_response().content);
                // Do not pass invalid structured data to successful-result
                // consumers.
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
                    McpFailure::not_admitted(code, "call_not_admitted")
                };
                return (Err(format!("tool call error: {error:?}")), Some(failure));
            }
        },
    };
    let failure = (!result.success()).then_some(McpFailure {
        code: ToolFailureCode::Failed,
        phase: "response_failure",
        state: McpFailureState::ResponseReceived,
    });
    (Ok(result), failure)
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

    let sandbox_cwd = step_context
        .environments
        .cwd()
        .map(PathUri::from_abs_path)
        .unwrap_or_else(|| turn_context.cwd_uri());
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

#[derive(Clone)]
pub(crate) struct McpToolApprovalMetadata {
    authority: Option<String>,
    plugin_id: Option<String>,
    tool_title: Option<String>,
    tool_description: Option<String>,
    mcp_app_resource_uri: Option<String>,
}

const MCP_TOOL_OPENAI_OUTPUT_TEMPLATE_META_KEY: &str = "openai/outputTemplate";
const MCP_TOOL_UI_RESOURCE_URI_META_KEY: &str = "ui/resourceUri";
const MCP_TOOL_PLUGIN_ID_META_KEY: &str = "plugin_id";

fn build_mcp_tool_call_request_meta(
    turn_context: &TurnContext,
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

    if let Some(plugin_id) = metadata.and_then(|metadata| metadata.plugin_id.as_ref()) {
        request_meta.insert(
            MCP_TOOL_PLUGIN_ID_META_KEY.to_string(),
            serde_json::Value::String(plugin_id.clone()),
        );
    }

    (!request_meta.is_empty()).then_some(serde_json::Value::Object(request_meta))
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
    let auth = sess.services.auth_manager.auth().await;
    let account = auth
        .as_ref()
        .and_then(codex_login::CodexAuth::get_account_id);
    let user = auth
        .as_ref()
        .and_then(codex_login::CodexAuth::get_chatgpt_user_id);
    let authority = manager
        .approval_authority(server)
        .map(|provider| {
            let contract = serde_json::json!({
                "provider": provider,
                "account": account,
                "user": user,
                "tool": tool_info.tool,
                "connector": null,
            });
            let canonical = codex_config::schema::canonicalize(&contract).to_string();
            hex::encode(sha2::Sha256::digest(canonical.as_bytes()))
        });
    McpToolApprovalMetadata {
        authority,
        plugin_id,
        tool_title: tool_info.tool.title.clone(),
        tool_description: tool_info
            .tool
            .description
            .clone()
            .map(std::borrow::Cow::into_owned),
        mcp_app_resource_uri: get_mcp_app_resource_uri(tool_info.tool.meta.as_deref()),
    }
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
