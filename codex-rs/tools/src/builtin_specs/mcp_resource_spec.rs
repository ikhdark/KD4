use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use codex_protocol::nonblank_text::nonblank_text_schema_pattern;
use serde_json::json;
use std::collections::BTreeMap;

const LIST_RESOURCES_SERVER_DESCRIPTION: &str =
    "MCP server name. Omit to list the selected resource kind from eligible enabled servers supporting resources.";
const LIST_RESOURCES_CURSOR_DESCRIPTION: &str =
    "Opaque cursor of a collection that a bound or failure ended. Collecting goes on from there. It requires `server` and must come from the same resource kind.";
const LIST_RESOURCES_KIND_DESCRIPTION: &str =
    "Catalog to list: `resources` (default) returns concrete resources; `templates` returns parameterized URI templates under `resourceTemplates`. Cursors are specific to one server and kind.";
const LIST_MCP_RESOURCES_DESCRIPTION: &str = concat!(
    "Lists resources (default), or parameterized URI templates with `kind: \"templates\"`, provided by MCP servers. ",
    "Use a known relevant resource or template for the requested source and scope. ",
    "Do not list entries as a prerequisite for public web research or tool discovery. ",
    "truncated, omittedCount, remainingServers and omittedMetadataCount describe preview limits, not unvisited pages. ",
    "To fetch unvisited pages, pass a returned nextCursor (single server) or nextCursors[server] (aggregate) unchanged as cursor with that exact server and kind. ",
    "In Code Mode, inspect the returned rows and cursor fields directly; printing the entire result shows a bounded preview. ",
    "If a needed cursor is missing from a truncated preview, use read_tool_output with the supplied artifact_id (in Code Mode, canonical_recovery.artifact_id) and json_pointer /nextCursor or /nextCursors. ",
    "For one aggregate server select /nextCursors/<server>, escaping ~ as ~0 and / as ~1 in the server name. ",
    "A missing preview field is not evidence that paging is complete. ",
    "Recover needed omitted rows from the same artifact with json_pointer /resources or /resourceTemplates (or exact rows).",
);
const READ_RESOURCE_SERVER_DESCRIPTION: &str =
    "MCP server name, supplied by the user, retained evidence, or resource discovery. Listing is not required for a known identity.";
const READ_RESOURCE_URI_DESCRIPTION: &str =
    "Resource URI supplied by the user, retained evidence, or resource discovery. For a known uriTemplate, fill every required variable to produce a concrete URI.";
const READ_MCP_RESOURCE_DESCRIPTION: &str =
    "Read a specific authorized MCP resource directly when its server and URI are known from the user or retained evidence. List resources or templates only when discovery is necessary; a known template must be instantiated with every required variable. In Code Mode, inspect `contents` directly; printing the entire result shows a bounded preview without encoded blobs. If a retained artifact is present, use read_tool_output for omitted content instead of reading the resource again. A preview row's sourceIndex identifies its original /contents/N path; top-level metadata is at /_meta.";

pub fn create_list_mcp_resources_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "server".to_string(),
            nonblank_selector(LIST_RESOURCES_SERVER_DESCRIPTION).allow_null(),
        ),
        (
            "cursor".to_string(),
            nonblank_selector(LIST_RESOURCES_CURSOR_DESCRIPTION).allow_null(),
        ),
        (
            "kind".to_string(),
            JsonSchema::string_enum(
                vec![json!("resources"), json!("templates")],
                Some(LIST_RESOURCES_KIND_DESCRIPTION.to_string()),
            ),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: "list_mcp_resources".to_string(),
        description: LIST_MCP_RESOURCES_DESCRIPTION.to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, None, Some(false.into())),
        output_schema: None,
    })
}

fn nonblank_selector(description: &str) -> JsonSchema {
    JsonSchema {
        pattern: Some(nonblank_text_schema_pattern()),
        ..JsonSchema::string(Some(description.to_string()))
    }
}

pub fn create_read_mcp_resource_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "server".to_string(),
            nonblank_selector(READ_RESOURCE_SERVER_DESCRIPTION),
        ),
        (
            "uri".to_string(),
            nonblank_selector(READ_RESOURCE_URI_DESCRIPTION),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: "read_mcp_resource".to_string(),
        description:
            READ_MCP_RESOURCE_DESCRIPTION.to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["server".to_string(), "uri".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

