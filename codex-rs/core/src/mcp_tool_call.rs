//! Running one MCP tool call through approval, dispatch and result.

mod approval;
mod events;

use events::McpToolCallEvents;

use approval::McpToolApprovalDecision;
use approval::maybe_request_mcp_tool_approval;

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::tools::hook_names::HookToolName;
use codex_mcp::McpCatalogGap;
use codex_mcp::McpConnectionManager;
use codex_mcp::McpOutputContractError;
use codex_mcp::mcp_tool_contract_matches;
use codex_mcp::ToolInfo;
use codex_mcp::tool_is_model_visible;
use codex_protocol::approvals::ElicitationReplyFailure;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::mcp::with_tool_call_progress_token_meta;
use codex_protocol::mcp::with_tool_call_thread_id_meta;
use codex_protocol::protocol::McpInvocation;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_rmcp_client::is_timeout_error;
use codex_rmcp_client::is_terminal_tool_error;
use codex_rmcp_client::is_transport_failure;
use serde_json::Value as JsonValue;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

mod telemetry;
mod failure;
mod request_metadata;

use telemetry::emit_mcp_call_metrics;
use telemetry::mcp_call_metric_outcome;
use telemetry::record_mcp_result_span_telemetry;
pub(crate) use request_metadata::McpToolApprovalMetadata;
use failure::McpFailure;
use failure::McpFailurePhase;
use failure::McpToolCallOutcome;
use request_metadata::augment_mcp_tool_request_meta_with_sandbox_state;
use request_metadata::build_mcp_tool_call_request_meta;
use request_metadata::mcp_tool_metadata_from_tool_info;
use telemetry::McpToolCallSpanFields;
use telemetry::mcp_tool_call_span;

const TOOL_NO_LONGER_AVAILABLE: &str = "MCP tool is no longer available; no tool was executed";
const PROVIDER_AUTHORITY_CHANGED: &str =
    "MCP provider authority changed during approval; no tool was executed. Request fresh consent.";

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

pub(crate) fn mcp_owner_call_id(turn: &TurnContext, call_id: &str) -> String {
    format!("{}/{call_id}", turn.sub_id)
}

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
    let sampled_server = tool_info.server_name.as_str();
    let sampled_tool_name = tool_info.tool.name.as_ref();
    let owner_call_id = mcp_owner_call_id(turn_context, &call_id);
    let failure_receipt = |failure: McpFailure, reason: Option<&str>| {
        failure.into_tool_failure(&owner_call_id, sampled_server, sampled_tool_name, reason)
    };
    // Dispatch already parsed and validated the exact post-hook argument object.
    let cancelled = |tool_input| {
        let (message, failure) = McpFailure::cancelled(false);
        HandledMcpToolCall {
            result: CallToolResult::from_error_text(message.to_string()),
            failure: Some(failure_receipt(failure, None)),
            tool_input,
        }
    };
    if cancellation_token.is_cancelled() {
        return cancelled(arguments);
    }

    let live = tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => return cancelled(arguments),
        live = visible_mcp_tool(manager, tool_info) => live,
    };
    let metadata = match live.as_ref() {
        Ok(Some(tool)) => tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return cancelled(arguments),
            metadata = mcp_tool_metadata_from_tool_info(&sess, manager, tool) => Some(metadata),
        },
        Ok(None) | Err(_) => None,
    };
    let current = live.as_ref().ok().and_then(Option::as_ref).unwrap_or(tool_info);
    let invocation = McpInvocation {
        server: current.server_name.clone(),
        tool: current.tool.name.to_string(),
        arguments: Some(arguments),
    };
    let events = McpToolCallEvents {
        call_id: &call_id,
        invocation: &invocation,
        metadata: metadata.as_ref(),
    };
    events.started(&sess, turn_context).await;
    let outcome = match live.as_ref() {
        Ok(Some(tool)) if mcp_tool_contract_matches(tool_info, tool) => {
            approve_and_dispatch_mcp_tool_call(
                &sess,
                step_context,
                &call_id,
                &invocation,
                tool,
                metadata.as_ref(),
                &cancellation_token,
            )
            .await
        }
        Err(gap) => unknown_mcp_tool(tool_info, *gap),
        Ok(stale) => {
            let (message, phase) = match stale {
                Some(tool) => (
                    changed_mcp_contract_message(tool),
                    McpFailurePhase::CatalogContractChanged,
                ),
                None => (
                    format!(
                        "MCP tool `{sampled_server}/{sampled_tool_name}` is no longer available to the model"
                    ),
                    McpFailurePhase::ToolNotOffered,
                ),
            };
            McpToolCallOutcome::skipped(message, McpFailure::new(ToolFailureCode::StaleInput, phase))
        }
    };
    events.completed(&sess, turn_context, &outcome).await;
    emit_mcp_call_metrics(
        turn_context,
        &outcome.metric,
        &invocation.server,
        &invocation.tool,
        outcome.metric_duration,
    );

    let reason = outcome.failure.as_ref().and_then(|_| failure::failure_reason(&outcome.result));
    HandledMcpToolCall {
        result: CallToolResult::from_result(outcome.result),
        tool_input: invocation
            .arguments
            .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new())),
        failure: outcome.failure.map(|failure| failure_receipt(failure, reason.as_deref())),
    }
}

// Neither initial discovery nor a refresh during approval may return a hidden
// tool's current schema or annotations to the model.
async fn visible_mcp_tool(
    manager: &McpConnectionManager,
    tool: &ToolInfo,
) -> Result<Option<ToolInfo>, McpCatalogGap> {
    let live = manager.tool_info(&tool.server_name, &tool.tool.name).await?;
    Ok(live.filter(tool_is_model_visible))
}

/// An unknown tool list neither withdraws the tool nor confirms its contract.
fn unknown_mcp_tool(tool: &ToolInfo, gap: McpCatalogGap) -> McpToolCallOutcome {
    let (code, phase) = match gap {
        McpCatalogGap::Refreshing => {
            (ToolFailureCode::RetryableFailure, McpFailurePhase::CatalogRefreshing)
        }
        McpCatalogGap::RefreshFailed => {
            (ToolFailureCode::RetryableFailure, McpFailurePhase::CatalogRefreshFailed)
        }
        McpCatalogGap::Unavailable => (ToolFailureCode::StaleInput, McpFailurePhase::ServerUnavailable),
    };
    McpToolCallOutcome::skipped(
        gap.refusal(&tool.server_name, &tool.tool.name),
        McpFailure::new(code, phase),
    )
}

async fn approve_and_dispatch_mcp_tool_call(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    call_id: &str,
    invocation: &McpInvocation,
    live_tool_info: &ToolInfo,
    metadata: Option<&McpToolApprovalMetadata>,
    cancellation_token: &CancellationToken,
) -> McpToolCallOutcome {
    let hook_tool_name = live_mcp_hook_tool_name(live_tool_info);
    let lifecycle_started = Instant::now();
    let observation = McpDispatchObservation::default();
    let operation = async {
        let approval_mode = step_context
            .mcp
            .manager()
            .tool_approval_mode(&invocation.server, &invocation.tool);

        if let Some(decision) = maybe_request_mcp_tool_approval(
            sess,
            step_context,
            call_id,
            invocation,
            &hook_tool_name,
            metadata,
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
                        McpFailure::new(
                            ToolFailureCode::PermissionDenied,
                            McpFailurePhase::ApprovalDeclined,
                        ),
                    );
                }
                McpToolApprovalDecision::Cancel => {
                    return McpToolCallOutcome::skipped(
                        "MCP tool approval was cancelled".to_string(),
                        McpFailure::new(ToolFailureCode::Cancelled, McpFailurePhase::ApprovalCancelled),
                    );
                }
                McpToolApprovalDecision::NoDecision(failure) => {
                    let (message, reason) = match failure {
                        ElicitationReplyFailure::ClientUnavailable => (
                            "MCP tool approval could not reach an authorized client",
                            McpFailurePhase::ApprovalClientUnavailable,
                        ),
                        ElicitationReplyFailure::MissingResponse => (
                            "MCP tool approval did not receive a client response",
                            McpFailurePhase::ApprovalMissingResponse,
                        ),
                        ElicitationReplyFailure::InvalidResponse => (
                            "MCP tool approval received an invalid client response",
                            McpFailurePhase::ApprovalInvalidResponse,
                        ),
                    };
                    return McpToolCallOutcome::skipped(
                        message.to_string(),
                        McpFailure::new(ToolFailureCode::RequiredOperationBlocked, reason),
                    );
                }
            }
        }

        execute_approved_mcp_tool_call(
            sess.as_ref(),
            step_context.as_ref(),
            call_id,
            invocation,
            live_tool_info,
            metadata,
            &observation,
        )
        .await
    };
    tokio::pin!(operation);
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => McpToolCallOutcome::cancelled(
            lifecycle_started.elapsed(),
            observation.attempted.load(Ordering::Acquire),
        ),
        outcome = &mut operation => outcome,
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

    // Approval may wait on user input. Do not carry its authority over a catalog
    // change, even when the sampled contract was current at handler entry.
    match visible_mcp_tool(step_context.mcp.manager(), tool_info).await {
        Ok(Some(live)) if mcp_tool_contract_matches(tool_info, &live) => {}
        Err(gap) => return unknown_mcp_tool(tool_info, gap),
        Ok(live) => {
            return McpToolCallOutcome::skipped(
                live.as_ref()
                    .map(changed_mcp_contract_message)
                    .unwrap_or_else(|| {
                        TOOL_NO_LONGER_AVAILABLE.to_string()
                    }),
                McpFailure::new(
                    ToolFailureCode::StaleInput,
                    McpFailurePhase::CatalogChangedDuringApproval,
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
            PROVIDER_AUTHORITY_CHANGED.into(),
            McpFailure::new(
                ToolFailureCode::PermissionDenied,
                McpFailurePhase::AuthorityChangedDuringApproval,
            ),
        );
    }

    let start = Instant::now();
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
    let metric = (!span.is_disabled()).then(|| {
        let metric = mcp_call_metric_outcome(&result);
        record_mcp_result_span_telemetry(&span, &result, &metric);
        metric
    });
    if let Err(error) = &result {
        tracing::warn!("MCP tool call error: {error:?}");
    }
    let duration = start.elapsed();
    McpToolCallOutcome {
        metric: metric.unwrap_or_else(|| mcp_call_metric_outcome(&result)),
        result,
        failure,
        duration,
        metric_duration: Some(duration),
    }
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
                Some(McpFailure::new(ToolFailureCode::Failed, McpFailurePhase::RequestMetadata)),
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
                    Some(McpFailure::new(ToolFailureCode::Failed, McpFailurePhase::OutputContract)),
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
                let phase = if !dispatched.load(Ordering::Acquire) {
                    McpFailurePhase::CallNotAdmitted
                } else if is_transport_failure(&error) {
                    McpFailurePhase::Transport
                } else if is_terminal_tool_error(&error) {
                    McpFailurePhase::ResponseFailure
                } else {
                    McpFailurePhase::CallWithoutValidResponse
                };
                return (Err(format!("tool call error: {error:?}")), Some(McpFailure::new(code, phase)));
            }
        },
    };
    let failure = (!result.success()).then_some(McpFailure::new(
        ToolFailureCode::Failed,
        McpFailurePhase::ResponseFailure,
    ));
    (Ok(result), failure)
}
