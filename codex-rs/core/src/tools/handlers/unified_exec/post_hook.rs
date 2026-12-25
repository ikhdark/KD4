//! Owns the hook identity shared by a command launch with its later polls.

use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::PostToolUsePayload;

pub(super) fn unified_exec_hook_name(payload: &ToolPayload) -> Option<HookToolName> {
    matches!(payload, ToolPayload::Function { .. }).then(HookToolName::exec_command)
}

pub(super) fn post_unified_exec_tool_use_payload(
    invocation: &ToolInvocation,
    result: &dyn ToolOutput,
    launch_input: Option<serde_json::Value>,
) -> Option<PostToolUsePayload> {
    let tool_name = unified_exec_hook_name(&invocation.payload)?;
    let tool_input = launch_input.or_else(|| result.post_tool_use_input(&invocation.payload))?;
    let tool_use_id = result.post_tool_use_id(&invocation.call_id);
    let tool_response = result.post_tool_use_response(&tool_use_id, &invocation.payload)?;
    Some(PostToolUsePayload {
        tool_name,
        tool_use_id,
        tool_input,
        tool_response,
    })
}
