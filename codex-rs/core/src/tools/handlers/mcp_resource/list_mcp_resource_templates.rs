use crate::FunctionCallError;
use codex_mcp::McpConnectionManager;

use super::ListResourcesArgs;
use super::McpResourcePreviewPlan;
use super::TEMPLATES;
use super::take_server_result;

pub(super) async fn list_resource_templates(
    manager: &McpConnectionManager,
    args: ListResourcesArgs,
) -> Result<(McpResourcePreviewPlan, serde_json::Value), FunctionCallError> {
    let ListResourcesArgs { server, cursor } = args;

    if let Some(server_name) = server {
        let collection = manager.list_resource_templates_for_server(&server_name, cursor).await;
        let result = take_server_result(collection, &server_name, "resources/templates/list")?;
        TEMPLATES.single(&server_name, &result)
    } else {
        let collection = manager
            .list_all_resource_templates(codex_mcp::ALL_SERVERS_PATIENCE)
            .await;
        TEMPLATES.all(&collection)
    }
}
