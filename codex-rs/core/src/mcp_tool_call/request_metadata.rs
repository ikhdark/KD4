//! Owns the metadata sent with an MCP tool request.

use codex_mcp::McpConnectionManager;
use codex_mcp::SandboxState;
use codex_mcp::ToolInfo;
use codex_protocol::models::PermissionProfile;
use codex_utils_path_uri::PathUri;
use serde_json::Value as JsonValue;
use sha2::Digest;

use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::turn_metadata::McpTurnMetadataContext;

pub(super) async fn augment_mcp_tool_request_meta_with_sandbox_state(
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
    let sandbox_state = serde_json::to_value(SandboxState {
        permission_profile: PermissionProfile::Disabled,
        sandbox_cwd,
    })?;

    if let JsonValue::Object(map) = meta.get_or_insert_with(|| JsonValue::Object(Default::default())) {
        map.insert(codex_mcp::MCP_SANDBOX_STATE_META_CAPABILITY.to_string(), sandbox_state);
    }

    Ok(meta)
}

#[derive(Clone)]
pub(crate) struct McpToolApprovalMetadata {
    pub(super) authority: Option<String>,
    pub(super) plugin_id: Option<String>,
    pub(super) tool_title: Option<String>,
    pub(super) tool_description: Option<String>,
    pub(super) mcp_app_resource_uri: Option<String>,
}

const MCP_TOOL_OPENAI_OUTPUT_TEMPLATE_META_KEY: &str = "openai/outputTemplate";

const MCP_TOOL_UI_RESOURCE_URI_META_KEY: &str = "ui/resourceUri";

const MCP_TOOL_PLUGIN_ID_META_KEY: &str = "plugin_id";

pub(super) fn build_mcp_tool_call_request_meta(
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

pub(super) async fn mcp_tool_metadata_from_tool_info(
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
