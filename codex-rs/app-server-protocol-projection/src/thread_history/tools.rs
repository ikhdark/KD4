//! Project legacy tool events into history items without owning replay orchestration.

use super::LegacyToolFamily;
use super::ThreadHistoryBuilder;
use codex_app_server_protocol_types::DynamicToolCallOutputContentItem;
use codex_app_server_protocol_types::DynamicToolCallStatus;
use codex_app_server_protocol_types::McpToolCallAppContext;
use codex_app_server_protocol_types::McpToolCallError;
use codex_app_server_protocol_types::McpToolCallResult;
use codex_app_server_protocol_types::McpToolCallStatus;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::WebSearchItem;
use codex_app_server_protocol_types::build_command_execution_begin_item;
use codex_app_server_protocol_types::build_command_execution_end_item;
use codex_app_server_protocol_types::build_file_change_approval_request_item;
use codex_app_server_protocol_types::build_file_change_begin_item;
use codex_app_server_protocol_types::build_file_change_end_item;
use codex_app_server_protocol_types::command_actions_for_path_uri;
use codex_app_server_protocol_types::command_display_string_for_path_uri;
use codex_app_server_protocol_types::CommandExecutionStatus;
use codex_app_server_protocol_types::web_search_action_from_core;
use codex_extension_items::image_generation::ImageGenerationItem;
use codex_protocol::protocol::ApplyPatchApprovalRequestEvent;
use codex_protocol::protocol::DynamicToolCallResponseEvent;
use codex_protocol::protocol::ExecCommandBeginEvent;
use codex_protocol::protocol::ExecCommandEndEvent;
use codex_protocol::protocol::ImageGenerationBeginEvent;
use codex_protocol::protocol::ImageGenerationEndEvent;
use codex_protocol::protocol::McpToolCallBeginEvent;
use codex_protocol::protocol::McpToolCallEndEvent;
use codex_protocol::protocol::PatchApplyBeginEvent;
use codex_protocol::protocol::PatchApplyEndEvent;
use codex_protocol::protocol::ViewImageToolCallEvent;
use codex_protocol::protocol::WebSearchBeginEvent;
use codex_protocol::protocol::WebSearchEndEvent;

impl ThreadHistoryBuilder {
    pub(super) fn skeletal_web_search(id: String) -> ThreadItem {
        ThreadItem::WebSearch(WebSearchItem {
            id,
            status: None,
            error: None,
            query: String::new(),
            action: None,
        })
    }

    pub(super) fn handle_web_search_begin(&mut self, payload: &WebSearchBeginEvent) {
        if self.current_turn_has_item(&payload.call_id) {
            return;
        }
        self.upsert_item_in_current_turn(Self::skeletal_web_search(payload.call_id.clone()));
    }

    pub(super) fn handle_web_search_end(&mut self, payload: &WebSearchEndEvent) {
        if self.omit_page_payloads {
            self.upsert_legacy_tool_end(
                Self::skeletal_web_search(payload.call_id.clone()),
                LegacyToolFamily::WebSearch,
            );
            return;
        }
        let item = ThreadItem::WebSearch(WebSearchItem {
            status: None,
            error: None,
            id: payload.call_id.clone(),
            query: payload.query.clone(),
            action: Some(web_search_action_from_core(payload.action.clone())),
        });
        self.upsert_legacy_tool_end(item, LegacyToolFamily::WebSearch);
    }

    pub(super) fn handle_exec_command_begin(&mut self, payload: &ExecCommandBeginEvent) {
        if self.omit_tool_payloads {
            self.upsert_item_in_turn_id(
                &payload.turn_id,
                Self::omitted_tool_item(payload.call_id.clone()),
            );
            return;
        }
        let item = build_command_execution_begin_item(payload);
        self.upsert_item_in_turn_id(&payload.turn_id, item);
    }

    pub(super) fn handle_exec_command_end(&mut self, payload: &ExecCommandEndEvent) {
        if self.omit_tool_payloads {
            self.upsert_item_in_turn_id(
                &payload.turn_id,
                Self::omitted_tool_item(payload.call_id.clone()),
            );
            return;
        }
        let location = self.scoped_item_location(&payload.turn_id, &payload.call_id);
        if location.is_some_and(|location| command_end_is_noop(self.item_at(location), payload))
        {
            return;
        }
        let item = build_command_execution_end_item(payload);
        // Command completions can arrive out of order. Unified exec may return
        // while a PTY is still running, then emit ExecCommandEnd later from a
        // background exit watcher when that process finally exits. By then, a
        // newer user turn may already have started. Route by event turn_id so
        // replay preserves the original turn association.
        if let Some(location) = location {
            self.store_item_at(location, item);
        } else {
            self.upsert_item_in_turn_id(&payload.turn_id, item);
        }
    }

    pub(super) fn handle_apply_patch_approval_request(
        &mut self,
        payload: &ApplyPatchApprovalRequestEvent,
    ) {
        let item = if self.omit_tool_payloads {
            Self::omitted_tool_item(payload.call_id.clone())
        } else {
            build_file_change_approval_request_item(payload)
        };
        if payload.turn_id.is_empty() {
            self.upsert_item_in_current_turn(item);
        } else {
            self.upsert_item_in_turn_id(&payload.turn_id, item);
        }
    }

    pub(super) fn handle_patch_apply_begin(&mut self, payload: &PatchApplyBeginEvent) {
        let item = if self.omit_tool_payloads {
            Self::omitted_tool_item(payload.call_id.clone())
        } else {
            build_file_change_begin_item(payload)
        };
        if payload.turn_id.is_empty() {
            self.upsert_item_in_current_turn(item);
        } else {
            self.upsert_item_in_turn_id(&payload.turn_id, item);
        }
    }

    pub(super) fn handle_patch_apply_end(&mut self, payload: &PatchApplyEndEvent) {
        let item = if self.omit_tool_payloads {
            Self::omitted_tool_item(payload.call_id.clone())
        } else {
            build_file_change_end_item(payload)
        };
        if payload.turn_id.is_empty() {
            self.upsert_item_in_current_turn(item);
        } else {
            self.upsert_item_in_turn_id(&payload.turn_id, item);
        }
    }

    pub(super) fn handle_dynamic_tool_call_request(
        &mut self,
        payload: &codex_protocol::dynamic_tools::DynamicToolCallRequest,
    ) {
        if self.omit_tool_payloads {
            let item = Self::omitted_tool_item(payload.call_id.clone());
            if payload.turn_id.is_empty() {
                self.upsert_item_in_current_turn(item);
            } else {
                self.upsert_item_in_turn_id(&payload.turn_id, item);
            }
            return;
        }
        let item = ThreadItem::DynamicToolCall {
            id: payload.call_id.clone(),
            namespace: payload.namespace.clone(),
            tool: payload.tool.clone(),
            arguments: payload.arguments.clone(),
            status: DynamicToolCallStatus::InProgress,
            content_items: None,
            success: None,
            error: None,
            duration_ms: None,
        };
        if payload.turn_id.is_empty() {
            self.upsert_item_in_current_turn(item);
        } else {
            self.upsert_item_in_turn_id(&payload.turn_id, item);
        }
    }

    pub(super) fn handle_dynamic_tool_call_response(
        &mut self,
        payload: &DynamicToolCallResponseEvent,
    ) {
        if self.omit_tool_payloads {
            let item = Self::omitted_tool_item(payload.call_id.clone());
            if payload.turn_id.is_empty() {
                self.upsert_item_in_current_turn(item);
            } else {
                self.upsert_item_in_turn_id(&payload.turn_id, item);
            }
            return;
        }
        let status = if payload.success {
            DynamicToolCallStatus::Completed
        } else {
            DynamicToolCallStatus::Failed
        };
        let duration_ms = i64::try_from(payload.duration.as_millis()).ok();
        let location = self.scoped_item_location(&payload.turn_id, &payload.call_id);
        if location.is_some_and(|location| {
            dynamic_end_is_noop(self.item_at(location), payload, &status, duration_ms)
        })
        {
            return;
        }
        let item = ThreadItem::DynamicToolCall {
            id: payload.call_id.clone(),
            namespace: payload.namespace.clone(),
            tool: payload.tool.clone(),
            arguments: payload.arguments.clone(),
            status,
            content_items: Some(convert_dynamic_tool_content_items(&payload.content_items)),
            success: Some(payload.success),
            error: payload.error.clone(),
            duration_ms,
        };
        if let Some(location) = location {
            self.store_item_at(location, item);
        } else {
            self.upsert_item_in_turn_id(&payload.turn_id, item);
        }
    }

    pub(super) fn handle_mcp_tool_call_begin(&mut self, payload: &McpToolCallBeginEvent) {
        if self.omit_tool_payloads {
            self.upsert_item_in_current_turn(Self::skeletal_mcp_call(payload.call_id.clone()));
            return;
        }
        let item = ThreadItem::McpToolCall {
            id: payload.call_id.clone(),
            server: payload.invocation.server.clone(),
            tool: payload.invocation.tool.clone(),
            status: McpToolCallStatus::InProgress,
            arguments: payload
                .invocation
                .arguments
                .clone()
                .unwrap_or(serde_json::Value::Null),
            app_context: payload
                .connector_id
                .clone()
                .map(|connector_id| McpToolCallAppContext {
                    connector_id,
                    link_id: payload.link_id.clone(),
                    resource_uri: payload.mcp_app_resource_uri.clone(),
                    app_name: payload.app_name.clone(),
                    template_id: payload.template_id.clone(),
                    action_name: payload.action_name.clone(),
                }),
            mcp_app_resource_uri: payload.mcp_app_resource_uri.clone(),
            plugin_id: payload.plugin_id.clone(),
            result: None,
            error: None,
            duration_ms: None,
        };
        self.upsert_item_in_current_turn(item);
    }

    pub(super) fn handle_mcp_tool_call_end(&mut self, payload: &McpToolCallEndEvent) {
        if self.omit_tool_payloads {
            self.upsert_legacy_tool_end(
                Self::skeletal_mcp_call(payload.call_id.clone()),
                LegacyToolFamily::Mcp,
            );
            return;
        }
        let status = if payload.is_success() {
            McpToolCallStatus::Completed
        } else {
            McpToolCallStatus::Failed
        };
        let duration_ms = i64::try_from(payload.duration.as_millis()).ok();
        let (result, error) = match &payload.result {
            Ok(value) => (
                Some(Box::new(McpToolCallResult {
                    content: value.content.clone(),
                    structured_content: value.structured_content.clone(),
                    is_error: value.is_error,
                    meta: value.meta.clone(),
                })),
                None,
            ),
            Err(message) => (
                None,
                Some(McpToolCallError {
                    message: message.clone(),
                }),
            ),
        };
        let item = ThreadItem::McpToolCall {
            id: payload.call_id.clone(),
            server: payload.invocation.server.clone(),
            tool: payload.invocation.tool.clone(),
            status,
            arguments: payload
                .invocation
                .arguments
                .clone()
                .unwrap_or(serde_json::Value::Null),
            app_context: payload
                .connector_id
                .clone()
                .map(|connector_id| McpToolCallAppContext {
                    connector_id,
                    link_id: payload.link_id.clone(),
                    resource_uri: payload.mcp_app_resource_uri.clone(),
                    app_name: payload.app_name.clone(),
                    template_id: payload.template_id.clone(),
                    action_name: payload.action_name.clone(),
                }),
            mcp_app_resource_uri: payload.mcp_app_resource_uri.clone(),
            plugin_id: payload.plugin_id.clone(),
            result,
            error,
            duration_ms,
        };
        self.upsert_legacy_tool_end(item, LegacyToolFamily::Mcp);
    }

    pub(super) fn skeletal_mcp_call(id: String) -> ThreadItem {
        ThreadItem::McpToolCall {
            id,
            server: String::new(),
            tool: String::new(),
            status: McpToolCallStatus::InProgress,
            arguments: serde_json::Value::Null,
            app_context: None,
            mcp_app_resource_uri: None,
            plugin_id: None,
            result: None,
            error: None,
            duration_ms: None,
        }
    }

    pub(super) fn handle_view_image_tool_call(&mut self, payload: &ViewImageToolCallEvent) {
        if self.omit_page_payloads {
            self.upsert_item_in_current_turn(Self::omitted_tool_item(payload.call_id.clone()));
            return;
        }
        let item = ThreadItem::ImageView {
            environment: payload.environment.clone(),
            id: payload.call_id.clone(),
            path: payload.path.clone().into(),
        };
        self.upsert_item_in_current_turn(item);
    }

    pub(super) fn handle_image_generation_begin(&mut self, payload: &ImageGenerationBeginEvent) {
        if self.current_turn_has_item(&payload.call_id) {
            return;
        }
        self.upsert_item_in_current_turn(Self::skeletal_image_generation(payload.call_id.clone()));
    }

    pub(super) fn skeletal_image_generation(id: String) -> ThreadItem {
        ThreadItem::ImageGeneration(ImageGenerationItem {
            id,
            status: String::new(),
            revised_prompt: None,
            result: None,
            error: None,
            saved_path: None,
            provider_usage: None,
        })
    }

    pub(super) fn handle_image_generation_end(&mut self, payload: &ImageGenerationEndEvent) {
        if self.omit_tool_payloads {
            self.upsert_legacy_tool_end(
                Self::skeletal_image_generation(payload.call_id.clone()),
                LegacyToolFamily::ImageGeneration,
            );
            return;
        }
        // The legacy event has no receipt. Preserve it only from the resolved
        // owner, which need not be the active turn even when IDs are reused.
        let item = ThreadItem::ImageGeneration(ImageGenerationItem {
            id: payload.call_id.clone(),
            status: payload.status.clone(),
            revised_prompt: payload.revised_prompt.clone(),
            result: payload.result.clone(),
            error: payload.error.clone(),
            saved_path: payload.saved_path.clone(),
            provider_usage: None,
        });
        self.upsert_legacy_tool_end(item, LegacyToolFamily::ImageGeneration);
    }
}

// A paired canonical completion already owns the projected payload. Compare
// borrowed output in place, keeping both new late results and fields only
// present on the canonical item. In particular, None and Some("") differ.
fn command_end_is_noop(item: &ThreadItem, payload: &ExecCommandEndEvent) -> bool {
    let ThreadItem::CommandExecution {
        environment, output_metadata, stdout, stderr, command, cwd, process_id,
        source, status, command_actions, aggregated_output, exit_code, duration_ms, ..
    } = item else {
        return false;
    };
    let legacy_status = CommandExecutionStatus::from(&payload.status);
    *status == legacy_status
        && *exit_code == payload.exit_code
        && *duration_ms == Some(i64::try_from(payload.duration.as_millis()).unwrap_or(i64::MAX))
        && *environment == payload.environment
        && payload.output_metadata.as_ref().is_none_or(|new| output_metadata.as_ref() == Some(new))
        && *process_id == payload.process_id
        && *source == payload.source.into()
        && *cwd == payload.cwd.clone().into()
        && stdout.as_deref() == Some(payload.stdout.as_str())
        && stderr.as_deref() == Some(payload.stderr.as_str())
        && aggregated_output.as_deref() == (!payload.aggregated_output.is_empty()).then_some(payload.aggregated_output.as_str())
        && *command == command_display_string_for_path_uri(&payload.command, &payload.cwd)
        && *command_actions == command_actions_for_path_uri(&payload.parsed_cmd, &payload.cwd)
}

fn dynamic_end_is_noop(
    item: &ThreadItem,
    payload: &DynamicToolCallResponseEvent,
    status: &DynamicToolCallStatus,
    duration_ms: Option<i64>,
) -> bool {
    let ThreadItem::DynamicToolCall {
        namespace, tool, arguments, status: old_status, content_items, success,
        error, duration_ms: old_duration_ms, ..
    } = item else {
        return false;
    };
    use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem as CoreOutput;

    old_status == status && *success == Some(payload.success) && *old_duration_ms == duration_ms
        && *error == payload.error && *namespace == payload.namespace && *tool == payload.tool
        && *arguments == payload.arguments
        && content_items.as_ref().is_some_and(|old| {
            old.len() == payload.content_items.len()
                && old.iter().zip(&payload.content_items).all(|(old, new)| match (old, new) {
                    (DynamicToolCallOutputContentItem::InputText { text: old }, CoreOutput::InputText { text: new }) => old == new,
                    (DynamicToolCallOutputContentItem::InputImage { image_url: old }, CoreOutput::InputImage { image_url: new }) => old == new,
                    _ => false,
                })
        })
}

fn convert_dynamic_tool_content_items(
    items: &[codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem],
) -> Vec<DynamicToolCallOutputContentItem> {
    items
        .iter()
        .cloned()
        .map(DynamicToolCallOutputContentItem::from)
        .collect()
}
