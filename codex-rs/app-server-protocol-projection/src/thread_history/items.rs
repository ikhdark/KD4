use super::ThreadHistoryBuilder;
use codex_app_server_protocol_types::McpToolCallStatus;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::WebSearchItem;
use codex_extension_items::image_generation::ImageGenerationItem;
use codex_protocol::items::TurnItem as CoreItem;
use std::collections::HashMap;

impl ThreadHistoryBuilder {
    fn skeletal_web_search(id: String) -> ThreadItem {
        ThreadItem::WebSearch(WebSearchItem {
            id,
            status: None,
            error: None,
            query: String::new(),
            action: None,
        })
    }

    fn skeletal_mcp_call(id: String) -> ThreadItem {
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

    fn skeletal_image_generation(id: String) -> ThreadItem {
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

    fn omitted_tool_item(id: String) -> ThreadItem {
        ThreadItem::OmittedTool { id }
    }

    pub(super) fn materialize_item(&self, item: &CoreItem) -> ThreadItem {
        if !self.omit_tool_payloads {
            // Settled file bodies are a live delivery detail, not retained
            // history. A loaded resume should not return every before/after
            // copy from the thread's lifetime.
            if let CoreItem::FileChange(file_change) = item
                && file_change.effects.is_some()
            {
                return ThreadItem::from(CoreItem::FileChange(
                    codex_protocol::items::FileChangeItem {
                        id: file_change.id.clone(),
                        effects: None,
                        environment: file_change.environment.clone(),
                        changes: file_change.changes.clone(),
                        status: file_change.status.clone(),
                        auto_approved: file_change.auto_approved,
                        stdout: file_change.stdout.clone(),
                        stderr: file_change.stderr.clone(),
                    },
                ));
            }
            return ThreadItem::from(item.clone());
        }
        match item {
            CoreItem::UserMessage(user) => ThreadItem::UserMessage {
                id: user.id.clone(), client_id: None, is_turn_start: None, content: Vec::new(),
            },
            CoreItem::AgentMessage(agent) => ThreadItem::AgentMessage {
                id: agent.id.clone(), text: String::new(), phase: None,
                interruption: agent.interruption.as_ref().map(|_| String::new()),
            },
            CoreItem::Extension(codex_extension_items::ExtensionItem::WebSearch(_)) => {
                if self.omit_page_payloads {
                    Self::skeletal_web_search(item.id())
                } else {
                    ThreadItem::from(item.clone())
                }
            }
            CoreItem::McpToolCall(call) => Self::skeletal_mcp_call(call.id.clone()),
            CoreItem::ImageGeneration(call) => Self::skeletal_image_generation(call.id.clone()),
            CoreItem::Extension(codex_extension_items::ExtensionItem::ImageGeneration(call)) => {
                Self::skeletal_image_generation(call.id.clone())
            }
            CoreItem::ContextCompaction(compaction) => ThreadItem::ContextCompaction {
                id: compaction.id.clone(),
                status: compaction.status,
                source: compaction.source,
                tokens_before: None,
                tokens_after: None,
                omitted_image_count: None,
                retained_image_count: None,
                omitted_text: None,
            },
            CoreItem::Reasoning(_) => ThreadItem::Reasoning {
                id: item.id(), summary: Vec::new(), content: Vec::new(),
            },
            CoreItem::CollabAgentToolCall(call) => ThreadItem::CollabAgentToolCall {
                id: call.id.clone(), tool: call.tool.into(), status: call.status.into(),
                sender_thread_id: String::new(), receiver_thread_ids: Vec::new(),
                prompt: None, model: None, reasoning_effort: None, agents_states: HashMap::new(),
            },
            _ => Self::omitted_tool_item(item.id()),
        }
    }
}

pub(super) fn replace_turn_item(existing: &mut ThreadItem, mut item: ThreadItem) {
    // Keep command lineage that may have been available only at start, while
    // the scoped terminal item owns the outcome.
    if let (
        ThreadItem::CommandExecution {
            output_metadata,
            parent_call_id,
            parent_cell_id,
            runtime_tool_call_id,
            execution_id,
            ..
        },
        ThreadItem::CommandExecution {
            output_metadata: previous_metadata,
            parent_call_id: previous_parent,
            parent_cell_id: previous_cell,
            runtime_tool_call_id: previous_runtime,
            execution_id: previous_execution,
            ..
        },
    ) = (&mut item, &mut *existing)
    {
        if output_metadata.is_none() {
            *output_metadata = previous_metadata.take();
        }
        if parent_call_id.is_none() {
            *parent_call_id = previous_parent.take();
        }
        if parent_cell_id.is_none() {
            *parent_cell_id = previous_cell.take();
        }
        if runtime_tool_call_id.is_none() {
            *runtime_tool_call_id = previous_runtime.take();
        }
        if execution_id.is_none() {
            *execution_id = previous_execution.take();
        }
    }
    *existing = item;
}
