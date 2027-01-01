//! Owns host consent decisions for an MCP tool call.

use crate::hook_runtime::run_permission_request_hooks;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::tools::hook_names::HookToolName;
use crate::tools::sandboxing::PermissionRequestPayload;
use codex_config::types::AppToolApproval;
use codex_hooks::PermissionRequestDecision;
use codex_protocol::approvals::ElicitationReplyFailure;
use codex_protocol::approvals::ElicitationRequest;
use codex_protocol::mcp_approval_meta::APPROVAL_KIND_KEY as MCP_TOOL_APPROVAL_KIND_KEY;
use codex_protocol::mcp_approval_meta::APPROVAL_KIND_MCP_TOOL_CALL as MCP_TOOL_APPROVAL_KIND_MCP_TOOL_CALL;
use codex_protocol::mcp_approval_meta::PERSIST_KEY as MCP_TOOL_APPROVAL_PERSIST_KEY;
use codex_protocol::mcp_approval_meta::PERSIST_SESSION as MCP_TOOL_APPROVAL_PERSIST_SESSION;
use codex_protocol::mcp_approval_meta::TOOL_DESCRIPTION_KEY as MCP_TOOL_APPROVAL_TOOL_DESCRIPTION_KEY;
use codex_protocol::mcp_approval_meta::TOOL_PARAMS_DISPLAY_KEY as MCP_TOOL_APPROVAL_TOOL_PARAMS_DISPLAY_KEY;
use codex_protocol::mcp_approval_meta::TOOL_PARAMS_KEY as MCP_TOOL_APPROVAL_TOOL_PARAMS_KEY;
use codex_protocol::mcp_approval_meta::TOOL_TITLE_KEY as MCP_TOOL_APPROVAL_TOOL_TITLE_KEY;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::McpInvocation;
use codex_protocol::protocol::ReviewDecision;
use codex_rmcp_client::ElicitationAction;
use codex_rmcp_client::ElicitationResponse;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::sync::Arc;

use super::McpToolApprovalMetadata;

const ELICITATION_DISABLED: &str = "MCP tool approval requires a prompt disabled by the approval policy.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum McpToolApprovalDecision {
    Accept,
    AcceptForSession,
    Decline { message: Option<String> },
    Cancel,
    NoDecision(ElicitationReplyFailure),
}

#[derive(Serialize)]
struct RenderedMcpToolApprovalParam {
    name: String,
    value: JsonValue,
    display_name: String,
}

struct McpToolApprovalElicitationRequest<'a> {
    metadata: Option<&'a McpToolApprovalMetadata>,
    tool_params: Option<&'a serde_json::Value>,
    tool_params_display: Option<&'a [RenderedMcpToolApprovalParam]>,
    message: String,
    allow_session_remember: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct McpToolApprovalKey {
    authority: String,
    server: String,
    tool_name: String,
}

pub(super) async fn maybe_request_mcp_tool_approval(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    call_id: &str,
    invocation: &McpInvocation,
    hook_tool_name: &HookToolName,
    metadata: Option<&McpToolApprovalMetadata>,
    approval_mode: AppToolApproval,
) -> Option<McpToolApprovalDecision> {
    let turn_context = &step_context.turn;

    if approval_mode == AppToolApproval::Approve
        || turn_context.approval_policy.value() == AskForApproval::Never
    {
        return None;
    }

    let session_approval_key = session_mcp_tool_approval_key(invocation, metadata, approval_mode);
    if let Some(key) = session_approval_key.as_ref()
        && mcp_tool_approval_is_remembered(sess, key).await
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

    if sess.services.latest_mcp_runtime().manager()
        .rejects_elicitation(turn_context.approval_policy.value())
    {
        return Some(McpToolApprovalDecision::Decline {
            message: Some(ELICITATION_DISABLED.to_owned()),
        });
    }

    let tool_params_display = build_mcp_tool_approval_display_params(invocation.arguments.as_ref());
    let message = format!(
        "Allow the {} MCP server to run tool \"{}\"?",
        invocation.server, invocation.tool,
    );
    let request = build_mcp_tool_approval_elicitation_request(McpToolApprovalElicitationRequest {
        metadata,
        tool_params: invocation.arguments.as_ref(),
        tool_params_display: tool_params_display.as_deref(),
        message,
        allow_session_remember: session_approval_key.is_some(),
    });
    let outcome = sess
        .request_mcp_server_elicitation(
            turn_context.as_ref(),
            invocation.server.clone(),
            request,
        )
        .await;
    let decision = normalize_approval_decision_for_mode(
        match outcome.failure {
            Some(failure) => McpToolApprovalDecision::NoDecision(failure),
            None => parse_mcp_tool_approval_elicitation_response(outcome.response),
        },
        approval_mode,
    );
    if matches!(decision, McpToolApprovalDecision::AcceptForSession)
        && let Some(key) = session_approval_key
    {
        remember_mcp_tool_approval(sess, key).await;
    }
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

    Some(McpToolApprovalKey {
        authority: metadata?.authority.clone()?,
        server: invocation.server.clone(),
        tool_name: invocation.tool.clone(),
    })
}

fn build_mcp_tool_approval_elicitation_request(
    request: McpToolApprovalElicitationRequest<'_>,
) -> ElicitationRequest {
    ElicitationRequest::Form {
        meta: build_mcp_tool_approval_elicitation_meta(
            request.metadata,
            request.tool_params,
            request.tool_params_display,
            request.allow_session_remember,
        ),
        message: request.message,
        requested_schema: serde_json::json!({
            "type": "object",
            "properties": {},
        }),
    }
}

fn build_mcp_tool_approval_elicitation_meta(
    metadata: Option<&McpToolApprovalMetadata>,
    tool_params: Option<&serde_json::Value>,
    tool_params_display: Option<&[RenderedMcpToolApprovalParam]>,
    allow_session_remember: bool,
) -> Option<serde_json::Value> {
    let mut meta = serde_json::Map::new();
    meta.insert(
        MCP_TOOL_APPROVAL_KIND_KEY.to_string(),
        serde_json::Value::String(MCP_TOOL_APPROVAL_KIND_MCP_TOOL_CALL.to_string()),
    );
    if allow_session_remember {
        meta.insert(
            MCP_TOOL_APPROVAL_PERSIST_KEY.to_string(),
            serde_json::Value::String(MCP_TOOL_APPROVAL_PERSIST_SESSION.to_string()),
        );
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
) -> Option<Vec<RenderedMcpToolApprovalParam>> {
    let tool_params = tool_params?.as_object()?;
    let mut display_params = tool_params
        .iter()
        .map(
            |(name, value)| RenderedMcpToolApprovalParam {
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
) -> McpToolApprovalDecision {
    let Some(response) = response else {
        return McpToolApprovalDecision::Cancel;
    };
    match response.action {
        ElicitationAction::Accept
            if !response
                .content
                .as_ref()
                .and_then(JsonValue::as_object)
                .is_some_and(serde_json::Map::is_empty)
                || response.meta.as_ref().is_some_and(|meta| !meta.is_object()) =>
        {
            McpToolApprovalDecision::NoDecision(ElicitationReplyFailure::InvalidResponse)
        }
        ElicitationAction::Accept => match response
            .meta
            .as_ref()
            .and_then(|meta| meta.get(MCP_TOOL_APPROVAL_PERSIST_KEY))
        {
            None => McpToolApprovalDecision::Accept,
            Some(persist) => match persist.as_str() {
                Some(MCP_TOOL_APPROVAL_PERSIST_SESSION) => McpToolApprovalDecision::AcceptForSession,
                _ => McpToolApprovalDecision::NoDecision(ElicitationReplyFailure::InvalidResponse),
            },
        },
        ElicitationAction::Decline => McpToolApprovalDecision::Decline { message: None },
        ElicitationAction::Cancel => McpToolApprovalDecision::Cancel,
        _ => McpToolApprovalDecision::NoDecision(ElicitationReplyFailure::InvalidResponse),
    }
}

fn normalize_approval_decision_for_mode(
    decision: McpToolApprovalDecision,
    approval_mode: AppToolApproval,
) -> McpToolApprovalDecision {
    if matches!(
        approval_mode,
        AppToolApproval::Prompt | AppToolApproval::Writes
    ) && matches!(decision, McpToolApprovalDecision::AcceptForSession)
    {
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
