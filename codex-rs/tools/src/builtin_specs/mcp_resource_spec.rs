use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use codex_protocol::validation::nonblank_text_schema_pattern;
use serde_json::json;
use std::collections::BTreeMap;

const LIST_RESOURCES_SERVER_DESCRIPTION: &str =
    "MCP server name. Omit to list the selected resource kind from eligible enabled servers supporting resources.";
const LIST_RESOURCES_CURSOR_DESCRIPTION: &str =
    "Opaque cursor for an explicit single-server page. Omit to start at the first page; page_only, prefix stopping, bounds or failures can limit collection. A cursor requires `server` and must come from the same resource kind.";
const LIST_RESOURCES_STOP_PREFIX_DESCRIPTION: &str =
    "For concrete resources on an explicit server, without a cursor or `page_only: true`: collect complete pages through the first page containing a URI with this exact nonempty prefix. Keep all visited rows in order and use nextCursor for any unvisited suffix. With no match, collect to the ordinary end, bound or failure.";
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
const LIST_RESOURCES_PAGE_ONLY_DESCRIPTION: &str =
    "With an explicit server, request just one page: the first page without a cursor or the continuation page with a cursor. Omit or set false without a cursor for bounded collection subject to any prefix stop.";
const READ_RESOURCE_SERVER_DESCRIPTION: &str =
    "MCP server name exactly as configured, supplied by the user, retained evidence, or resource discovery. Listing is not required for a known identity.";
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
        page_only_property(),
        (
            "stop_after_uri_prefix".to_string(),
            nonblank_selector(LIST_RESOURCES_STOP_PREFIX_DESCRIPTION),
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
        parameters: listing_parameters(properties),
        output_schema: None,
    })
}

fn nonblank_selector(description: &str) -> JsonSchema {
    JsonSchema {
        pattern: Some(nonblank_text_schema_pattern()),
        ..JsonSchema::string(Some(description.to_string()))
    }
}

fn listing_parameters(properties: BTreeMap<String, JsonSchema>) -> JsonSchema {
    let mode = |fields: &[(&str, JsonSchema)], required: &[&str], kind: JsonSchema| {
        let mut selectors = fields
            .iter()
            .map(|(name, schema)| ((*name).into(), schema.clone()))
            .collect::<BTreeMap<_, _>>();
        selectors.insert("kind".into(), kind);
        JsonSchema::object(
            selectors,
            (!required.is_empty()).then(|| required.iter().map(|name| (*name).into()).collect()),
            Some(false.into()),
        )
    };
    let not_page_only = JsonSchema {
        enum_values: Some(vec![json!(false)]),
        ..JsonSchema::boolean(None)
    };
    // server and cursor historically accept null as omission in the argument decoder.
    let modes = vec![
        mode(
            &[
                ("server", JsonSchema::null(None)),
                ("cursor", JsonSchema::null(None)),
                ("page_only", not_page_only.clone()),
            ],
            &[],
            JsonSchema::default(),
        ),
        mode(
            &[
                ("server", JsonSchema::string(None)),
                ("cursor", JsonSchema::default()),
                ("page_only", JsonSchema::default()),
            ],
            &["server"],
            JsonSchema::default(),
        ),
        mode(
            &[
                ("server", JsonSchema::string(None)),
                ("cursor", JsonSchema::null(None)),
                ("page_only", not_page_only),
                ("stop_after_uri_prefix", JsonSchema::default()),
            ],
            &["server", "stop_after_uri_prefix"],
            JsonSchema::string_enum(vec![json!("resources")], None),
        ),
    ];
    JsonSchema {
        one_of: Some(modes),
        ..JsonSchema::object(properties, None, Some(false.into()))
    }
}

fn page_only_property() -> (String, JsonSchema) {
    (
        "page_only".to_string(),
        JsonSchema::boolean(Some(LIST_RESOURCES_PAGE_ONLY_DESCRIPTION.to_string())),
    )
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

