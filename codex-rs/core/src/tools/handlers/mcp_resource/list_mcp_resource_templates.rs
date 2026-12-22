use crate::FunctionCallError;
use codex_mcp::McpConnectionManager;

use super::ListResourcesArgs;
use super::McpResourcePreviewPlan;
use super::TEMPLATES;
use super::list_mcp_server_page;
use super::take_server_result;

pub(super) async fn list_resource_templates(
    manager: &McpConnectionManager,
    args: ListResourcesArgs,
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
        TEMPLATES.single(&server_name, &result)
    } else {
        let collection = manager
            .list_all_resource_templates(/*all_servers*/ |_| true)
            .await;
        TEMPLATES.all(&collection)
    }
}
