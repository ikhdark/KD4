use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use codex_protocol::protocol::McpInvocation;

use super::ListResourceTemplatesPayload;
use super::ListResourcesArgs;
use super::canonical_all_list_resource_templates;
use super::canonical_single_list_resource_templates;
use super::execute_resource_call;
use super::list_mcp_server_page;
use super::serialize_function_output;
use super::take_server_result;

pub(super) async fn list_resource_templates(
invocation: ToolInvocation,
args: ListResourcesArgs,
arguments: Option<serde_json::Value>,
) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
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
    let ListResourcesArgs {
        server,
        cursor,
        page_only,
    } = args;

    let invocation = McpInvocation {
        server: server.clone().unwrap_or_else(|| "codex".to_string()),
        tool: tool_name.name,
        arguments: arguments.clone(),
    };

    let truncation_policy = turn.model_info.truncation_policy.into();
    execute_resource_call(
        &session,
        &turn,
        &call_id,
        invocation,
        cancellation_token,
        async {
            let (payload, canonical) = if let Some(server_name) = server.clone() {
                let result = list_mcp_server_page(
                    cursor.clone(),
                    page_only,
                    || async {
                        let collection = manager
                            .list_all_resource_templates(|candidate| candidate == server_name)
                            .await;
                        take_server_result(
                            collection,
                            &server_name,
                            "resources/templates/list",
                        )
                    },
                    |params| async {
                        manager
                            .list_resource_templates(&server_name, params)
                            .await
                            .map_err(|err| {
                                FunctionCallError::RespondToModel(format!(
                                    "resources/templates/list failed: {err:#}"
                                ))
                            })
                    },
                )
                .await?;
                let canonical =
                    canonical_single_list_resource_templates(&server_name, &result)?;
                let payload = ListResourceTemplatesPayload::from_single_server(
                    server_name,
                    result,
                    truncation_policy,
                )?;
                (payload, canonical)
            } else {
                let collection = manager
                    .list_all_resource_templates(/*all_servers*/ |_| true)
                    .await;
                let canonical = canonical_all_list_resource_templates(&collection)?;
                let payload = ListResourceTemplatesPayload::from_all_servers(
                    collection,
                    truncation_policy,
                )?;
                (payload, canonical)
            };
            serialize_function_output(payload, canonical, truncation_policy)
        },
    )
    .await

}
