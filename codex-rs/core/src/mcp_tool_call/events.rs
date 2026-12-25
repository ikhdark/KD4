use super::*;
use codex_protocol::items::McpToolCallError;
use codex_protocol::items::McpToolCallItem;
use codex_protocol::items::McpToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_utils_pty::DEFAULT_OUTPUT_BYTES_CAP;

const EVENT_PREVIEW_TRUNCATED: &str =
    "event preview truncated; this event does not contain the original result or certify its retention";

const MCP_TOOL_CALL_EVENT_RESULT_MAX_BYTES: usize = DEFAULT_OUTPUT_BYTES_CAP;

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
                "notice": EVENT_PREVIEW_TRUNCATED,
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

pub(super) struct McpToolCallEvents<'a> {
    pub(super) call_id: &'a str,
    pub(super) invocation: &'a McpInvocation,
    pub(super) metadata: Option<&'a McpToolApprovalMetadata>,
}

impl McpToolCallEvents<'_> {
    fn item(&self) -> McpToolCallItem {
        McpToolCallItem {
            id: self.call_id.to_string(),
            server: self.invocation.server.clone(),
            tool: self.invocation.tool.clone(),
            arguments: self.invocation.arguments.clone().unwrap_or(JsonValue::Null),
            connector_id: None,
            mcp_app_resource_uri: self.metadata.and_then(|meta| meta.mcp_app_resource_uri.clone()),
            link_id: None,
            app_name: None,
            template_id: None,
            action_name: None,
            plugin_id: self.metadata.and_then(|meta| meta.plugin_id.clone()),
            status: McpToolCallStatus::InProgress,
            result: None,
            error: None,
            duration: None,
        }
    }

    pub(super) async fn started(&self, sess: &Session, turn_context: &TurnContext) {
        let item = TurnItem::McpToolCall(self.item());
        sess.emit_turn_item_started(turn_context, &item).await;
    }

    pub(super) async fn completed(
        &self,
        sess: &Session,
        turn_context: &TurnContext,
        outcome: &McpToolCallOutcome,
    ) {
        let (status, result, error) = match truncate_mcp_tool_result_for_event(&outcome.result) {
            Ok(result) if !result.success() => (McpToolCallStatus::Failed, Some(result), None),
            Ok(result) => (McpToolCallStatus::Completed, Some(result), None),
            Err(message) => (
                McpToolCallStatus::Failed,
                None,
                Some(McpToolCallError { message }),
            ),
        };
        let item = TurnItem::McpToolCall(McpToolCallItem {
            status,
            result,
            error,
            duration: Some(outcome.duration),
            ..self.item()
        });
        sess.emit_turn_item_completed(turn_context, item).await;
    }
}
