use crate::JsonSchema;
use crate::LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME;
use crate::REQUEST_PLUGIN_INSTALL_TOOL_NAME;
use crate::ResponsesApiTool;
use crate::TOOL_SEARCH_TOOL_NAME;
use crate::ToolSpec;
use serde_json::json;

fn list_available_plugins_to_install_output_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "tools": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "name": { "type": "string" },
                        "description": { "type": ["string", "null"] },
                        "has_skills": { "type": "boolean" },
                        "mcp_server_names": {
                            "type": "array",
                            "items": { "type": "string" }
                        }
                    },
                    "required": [
                        "id",
                        "name",
                        "description",
                        "has_skills",
                        "mcp_server_names"
                    ],
                    "additionalProperties": false
                }
            }
        },
        "required": ["tools"],
        "additionalProperties": false
    })
}

pub fn create_list_available_plugins_to_install_tool() -> ToolSpec {
    let description = format!(
        "# List plugin install candidates\n\nUse this tool only when both are true:\n- The user explicitly asks to use a specific plugin that is not already available in the current context or active `tools` list.\n- `{TOOL_SEARCH_TOOL_NAME}` is not available, or it has already been called and did not find or make the requested tool callable.\n\nReturns known plugins that can be passed to `{REQUEST_PLUGIN_INSTALL_TOOL_NAME}`.\n"
    );

    ToolSpec::Function(ResponsesApiTool {
        name: LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME.to_string(),
        description,
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(Default::default(), Some(Vec::new()), Some(false.into())),
        output_schema: Some(list_available_plugins_to_install_output_schema().into()),
    })
}

