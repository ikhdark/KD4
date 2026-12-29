use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use codex_mcp::McpConnectionManager;
use codex_tools::builtin_specs::create_list_mcp_resources_tool;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_protocol::protocol::McpInvocation;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;

use super::list_mcp_resource_templates::list_resource_templates;
use super::ListResourcesArgs;
use super::McpResourcePreviewPlan;
use super::RESOURCES;
use super::execute_resource_call;
use super::list_mcp_server_page;
use super::parse_args_with_default;
use super::parse_arguments;
use super::serialize_function_output;
use super::take_server_result;
use super::take_selector;
use super::validate_optional_selector;

pub struct ListMcpResourcesHandler;

#[derive(Default, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum ResourceListKind {
    #[default]
    Resources,
    Templates,
}

impl ToolExecutor<ToolInvocation> for ListMcpResourcesHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(Self::TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_list_mcp_resources_tool()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl ListMcpResourcesHandler {
    const TOOL_NAME: &'static str = "list_mcp_resources";

    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let arguments = parse_arguments(&invocation.payload, Self::TOOL_NAME)?;
        // Keep the original arguments for lifecycle evidence; only the selector
        // decoder omits the canonical front door's operation discriminator.
        let mut selectors = arguments.clone();
        let kind = take_selector::<ResourceListKind>(&mut selectors, "kind")?.unwrap_or_default();
        let stop_after_uri_prefix = validate_optional_selector(
            "stop_after_uri_prefix",
            take_selector(&mut selectors, "stop_after_uri_prefix")?,
        )?;
        let args: ListResourcesArgs = parse_args_with_default(selectors)?;
        let args = args.normalize()?;
        if stop_after_uri_prefix.is_some()
            && (args.server.is_none() || args.cursor.is_some() || kind == ResourceListKind::Templates)
        {
            return Err(super::settled_recovery_failure(FunctionCallError::RespondToModel(
                "stop_after_uri_prefix requires a server and can only list concrete resources without a cursor"
                    .to_string(),
            )));
        }
        if stop_after_uri_prefix.is_some() && args.page_only {
            return Err(super::settled_recovery_failure(FunctionCallError::RespondToModel(
                "stop_after_uri_prefix cannot be combined with page_only".to_string(),
            )));
        }
        let ToolInvocation {
            session,
            step_context,
            cancellation_token,
            call_id,
            tool_name,
            ..
        } = invocation;
        let turn = std::sync::Arc::clone(&step_context.turn);
        let manager = step_context.mcp.manager();

        let invocation = McpInvocation {
            server: args.server.clone().unwrap_or_else(|| "codex".to_string()),
            tool: match kind {
                ResourceListKind::Resources => Self::TOOL_NAME.to_string(),
                ResourceListKind::Templates => tool_name.name,
            },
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
                let (payload, canonical) = match kind {
                    ResourceListKind::Resources => list_resources(manager, args, stop_after_uri_prefix).await?,
                    ResourceListKind::Templates => list_resource_templates(manager, args).await?,
                };
                serialize_function_output(payload, canonical, truncation_policy)
            },
        )
        .await
    }
}

async fn list_resources(
    manager: &McpConnectionManager,
    args: ListResourcesArgs,
    stop_after_uri_prefix: Option<String>,
) -> Result<(McpResourcePreviewPlan, serde_json::Value), FunctionCallError> {
    let ListResourcesArgs {
        server,
        cursor,
        page_only,
    } = args;
    if let Some(server_name) = server {
        let result = list_mcp_server_page(
            cursor,
            page_only,
            || async {
                let collection = if let Some(prefix) = stop_after_uri_prefix.as_deref() {
                    manager
                        .list_resources_through_uri_prefix(&server_name, prefix)
                        .await
                } else {
                    manager
                        .list_resources_for_server(&server_name)
                        .await
                };
                take_server_result(
                    collection,
                    &server_name,
                    "resources/list",
                )
            },
            |params| async {
                manager
                    .list_resources(&server_name, params)
                    .await
                    .map_err(|err| {
                        FunctionCallError::RespondToModel(format!(
                            "resources/list failed: {err:#}"
                        ))
                    })
            },
        )
        .await?;
        RESOURCES.single(&server_name, &result)
    } else {
        let collection = manager
            .list_all_resources(|_| true)
            .await;
        RESOURCES.all(&collection)
    }
}

impl CoreToolRuntime for ListMcpResourcesHandler {
    fn only_observes(&self, _payload: &ToolPayload) -> bool {
        true
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }
}

