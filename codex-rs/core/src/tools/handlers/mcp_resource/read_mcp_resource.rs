use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use codex_tools::builtin_specs::create_read_mcp_resource_tool;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_protocol::protocol::McpInvocation;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

use rmcp::model::ReadResourceRequestParams;

use super::ReadResourceArgs;
use super::McpResourcePreviewPlan;
use super::canonical_read_resource;
use super::execute_resource_call;
use super::known_server;
use super::normalize_required_string;
use super::parse_args;
use super::parse_arguments;
use super::serialize_function_output;

pub struct ReadMcpResourceHandler;

impl ToolExecutor<ToolInvocation> for ReadMcpResourceHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(Self::TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_read_mcp_resource_tool()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl ReadMcpResourceHandler {
    const TOOL_NAME: &'static str = "read_mcp_resource";

    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            cancellation_token,
            call_id,
            payload,
            ..
        } = invocation;
        let turn = std::sync::Arc::clone(&step_context.turn);
        let manager = step_context.mcp.manager();

        let arguments = parse_arguments(&payload, Self::TOOL_NAME)?;
        let args: ReadResourceArgs = parse_args(arguments.clone())?;
        let ReadResourceArgs { server, uri } = args;
        let server = known_server(manager, &normalize_required_string("server", server)?)?;
        let uri = normalize_required_string("uri", uri)?;

        let invocation = McpInvocation {
            server: server.clone(),
            tool: Self::TOOL_NAME.to_string(),
            arguments,
        };

        let truncation_policy = turn.model_info.truncation_policy.into();
        execute_resource_call(
            &session,
            &turn,
            &call_id,
            invocation,
            cancellation_token,
            async {
                let result = manager
                    .read_resource(&server, ReadResourceRequestParams::new(uri.clone()))
                    .await
                    .map_err(|err| {
                        FunctionCallError::RespondToModel(format!("resources/read failed: {err:#}"))
                    })?;
                let canonical = canonical_read_resource(&server, &uri, &result)?;
                // Release the original resource bodies before budgeting the canonical copy.
                drop(result);
                serialize_function_output(McpResourcePreviewPlan::Read, canonical, truncation_policy)
            },
        )
        .await
    }
}

impl CoreToolRuntime for ReadMcpResourceHandler {
    fn only_observes(&self, _payload: &ToolPayload) -> bool {
        true
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }
}
