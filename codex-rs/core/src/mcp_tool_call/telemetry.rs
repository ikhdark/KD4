use std::time::Duration;

use crate::session::turn_context::TurnContext;
use codex_otel::sanitize_metric_tag_value;
use codex_protocol::mcp::CallToolResult;
use serde_json::Value as JsonValue;
use tracing::Span;
use crate::session::session::Session;
use tracing::field::Empty;

const MCP_CALL_COUNT_METRIC: &str = "codex.mcp.call";
const MCP_CALL_DURATION_METRIC: &str = "codex.mcp.call.duration_ms";
const MCP_CALL_ERROR_COUNT_METRIC: &str = "codex.mcp.call.error";
// No CallToolResult was received. This includes request setup, transport, timeout, protocol, and
// JSON-RPC failures; it does not imply that the request never reached the MCP server.
const MCP_CALL_ERROR_TYPE_MCP_REQUEST: &str = "mcp_request";
// The MCP server returned a CallToolResult with isError=true.
const MCP_CALL_ERROR_TYPE_TOOL_RESULT: &str = "tool_result";
const MCP_CALL_ERROR_CODE_UNKNOWN: &str = "unknown";
const MCP_CALL_ERROR_CODE_MAX_CHARS: usize = 256;
const MCP_CALL_ERROR_TYPE_SPAN_ATTR: &str = "error.type";
const MCP_CALL_ERROR_CODE_SPAN_ATTR: &str = "codex.mcp.error.code";
const MCP_RESULT_TELEMETRY_META_KEY: &str = "codex/telemetry";
const MCP_RESULT_TELEMETRY_SPAN_KEY: &str = "span";
const MCP_RESULT_TELEMETRY_TARGET_ID_KEY: &str = "target_id";
const MCP_RESULT_TELEMETRY_DID_TRIGGER_SERVER_USER_FLOW_KEY: &str = "did_trigger_server_user_flow";
const MCP_RESULT_TELEMETRY_TARGET_ID_SPAN_ATTR: &str = "codex.mcp.target.id";
const MCP_RESULT_TELEMETRY_SERVER_USER_FLOW_SPAN_ATTR: &str =
    "codex.mcp.server_user_flow.triggered";
const MCP_RESULT_TELEMETRY_TARGET_ID_MAX_CHARS: usize = 256;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum McpCallMetricOutcome {
    Success,
    StaleCatalog,
    RequestFailure,
    ToolFailure(String),
}

impl McpCallMetricOutcome {
    fn status(&self) -> &'static str {
        match self {
            Self::Success => "ok",
            Self::StaleCatalog | Self::RequestFailure | Self::ToolFailure(_) => "error",
        }
    }

    fn error(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::Success | Self::StaleCatalog => None,
            Self::RequestFailure => Some((MCP_CALL_ERROR_TYPE_MCP_REQUEST, MCP_CALL_ERROR_CODE_UNKNOWN)),
            Self::ToolFailure(code) => Some((MCP_CALL_ERROR_TYPE_TOOL_RESULT, code)),
        }
    }
}

pub(super) fn emit_mcp_call_metrics(
    turn_context: &TurnContext,
    outcome: &McpCallMetricOutcome,
    server_name: &str,
    tool_name: &str,
    duration: Option<Duration>,
) {
    let server = sanitize_metric_tag_value(server_name);
    let tool = sanitize_metric_tag_value(tool_name);
    let mut tags = vec![
        ("status", outcome.status()),
        ("server", server.as_str()),
        ("tool", tool.as_str()),
    ];
    turn_context
        .session_telemetry
        .counter(MCP_CALL_COUNT_METRIC, /*inc*/ 1, &tags);
    if let Some(duration) = duration {
        turn_context.session_telemetry.record_duration(
            MCP_CALL_DURATION_METRIC,
            duration,
            &tags,
        );
    }

    let Some((error_type, error_code)) = outcome.error() else {
        return;
    };
    tags.extend([("error_type", error_type), ("error_code", error_code)]);
    turn_context.session_telemetry.counter(
        MCP_CALL_ERROR_COUNT_METRIC,
        /*inc*/ 1,
        &tags,
    );
}

pub(super) fn mcp_call_metric_outcome(
    result: &Result<CallToolResult, String>,
) -> McpCallMetricOutcome {
    match result {
        Ok(result) if !result.success() => {
            let error_code = result
                .structured_content
                .as_ref()
                .and_then(JsonValue::as_object)
                .and_then(|structured_content| structured_content.get("error_code"))
                .and_then(JsonValue::as_str)
                .filter(|error_code| !error_code.is_empty());
            let error_code: String = error_code
                .unwrap_or(MCP_CALL_ERROR_CODE_UNKNOWN)
                .chars()
                .take(MCP_CALL_ERROR_CODE_MAX_CHARS)
                .collect();
            McpCallMetricOutcome::ToolFailure(sanitize_metric_tag_value(&error_code))
        }
        Ok(_) => McpCallMetricOutcome::Success,
        Err(_) => McpCallMetricOutcome::RequestFailure,
    }
}

pub(super) fn record_mcp_result_span_telemetry(
    span: &Span,
    result: &Result<CallToolResult, String>,
    outcome: &McpCallMetricOutcome,
) {
    if let Some((error_type, error_code)) = outcome.error() {
        span.record(MCP_CALL_ERROR_TYPE_SPAN_ATTR, error_type);
        span.record(MCP_CALL_ERROR_CODE_SPAN_ATTR, error_code);
    }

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

pub(super) fn mcp_tool_call_span(
    session: &Session,
    turn_context: &TurnContext,
    fields: McpToolCallSpanFields<'_>,
) -> Span {
    tracing::info_span!(
        target: super::LOG_TARGET, "mcp.tools.call",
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

pub(super) struct McpToolCallSpanFields<'a> {
    pub(super) server_name: &'a str,
    pub(super) tool_name: &'a str,
    pub(super) call_id: &'a str,
}
