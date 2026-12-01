use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use codex_protocol::validation::nonblank_text_schema_pattern;
use serde_json::json;
use std::collections::BTreeMap;

pub fn create_list_mcp_resources_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "server".to_string(),
            nonblank_selector(
                "MCP server name. Omit to list the selected resource kind from every configured server.",
            ).allow_null(),
        ),
        (
            "cursor".to_string(),
            nonblank_selector(
                "Opaque cursor for an explicit single-server page. Omit to collect all bounded pages from the selected server or servers. A cursor requires `server` and must come from the same resource kind.",
            ).allow_null(),
        ),
        page_only_property(),
        (
            "stop_after_uri_prefix".to_string(),
            nonblank_selector(
                "For concrete resources on an explicit server, without a cursor or `page_only: true`: collect complete pages through the first page containing a URI with this exact nonempty prefix. Keep all visited rows in order and use nextCursor for any unvisited suffix. With no match, collect to the ordinary end, bound or failure.",
            ),
        ),
        (
            "kind".to_string(),
            JsonSchema::string_enum(
                vec![json!("resources"), json!("templates")],
                Some("Catalog to list: `resources` (default) returns concrete resources; `templates` returns parameterized URI templates under `resourceTemplates`. Cursors are specific to one server and kind.".to_string()),
            ),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: "list_mcp_resources".to_string(),
        description: "Lists resources (default), or parameterized URI templates with `kind: \"templates\"`, provided by MCP servers. Use a known relevant resource or template for the requested source and scope. Do not list entries as a prerequisite for public web research or tool discovery. If an aggregate response includes `remainingServers`, those servers were omitted from the inline preview. Recover their retained entries with read_tool_output using the supplied artifact before listing them again. Use each server's cursor only to fetch pages not yet collected. In Code Mode, inspect the returned resource or template fields directly; printing the entire result shows a bounded preview.".to_string(),
        strict: false,
        defer_loading: None,
        parameters: listing_parameters(properties, /*supports_kind*/ true),
        output_schema: None,
    })
}

pub fn create_list_mcp_resource_templates_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "server".to_string(),
            nonblank_selector(
                "MCP server name. Omit to list resource templates from every configured server.",
            ).allow_null(),
        ),
        (
            "cursor".to_string(),
            nonblank_selector(
                "Opaque cursor for an explicit single-server page. Omit to collect all bounded pages from the selected server or servers. A cursor requires `server`.",
            ).allow_null(),
        ),
        page_only_property(),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: "list_mcp_resource_templates".to_string(),
        description: "Lists resource templates provided by MCP servers, such as parameterized files, database schemas, or application-specific information. Use a known relevant template for the requested source and scope. Do not list templates as a prerequisite for public web research or tool discovery. If an aggregate response includes `remainingServers`, those servers were omitted from the inline preview. Recover their retained entries with read_tool_output using the supplied artifact before listing them again. Use each server's cursor only to fetch pages not yet collected. In Code Mode, inspect the returned resource or template fields directly; printing the entire result shows a bounded preview.".to_string(),
        strict: false,
        defer_loading: None,
        parameters: listing_parameters(properties, /*supports_kind*/ false),
        output_schema: None,
    })
}

fn nonblank_selector(description: &str) -> JsonSchema {
    JsonSchema {
        pattern: Some(nonblank_text_schema_pattern()),
        ..JsonSchema::string(Some(description.to_string()))
    }
}

fn listing_parameters(
    properties: BTreeMap<String, JsonSchema>,
    supports_kind: bool,
) -> JsonSchema {
    let mode = |fields: &[(&str, JsonSchema)], required: &[&str], kind: JsonSchema| {
        let mut selectors = fields
            .iter()
            .map(|(name, schema)| ((*name).into(), schema.clone()))
            .collect::<BTreeMap<_, _>>();
        if supports_kind {
            selectors.insert("kind".into(), kind);
        }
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
    let mut modes = vec![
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
    ];
    if supports_kind {
        modes.push(mode(
            &[
                ("server", JsonSchema::string(None)),
                ("cursor", JsonSchema::null(None)),
                ("page_only", not_page_only),
                ("stop_after_uri_prefix", JsonSchema::default()),
            ],
            &["server", "stop_after_uri_prefix"],
            JsonSchema::string_enum(vec![json!("resources")], None),
        ));
    }
    JsonSchema {
        one_of: Some(modes),
        ..JsonSchema::object(properties, None, Some(false.into()))
    }
}

fn page_only_property() -> (String, JsonSchema) {
    (
        "page_only".to_string(),
        JsonSchema::boolean(Some(
            "With an explicit server, request just one page: the first page without a cursor or the continuation page with a cursor. Omit or set false to preserve exhaustive listing when no cursor is supplied.".to_string(),
        )),
    )
}

pub fn create_read_mcp_resource_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "server".to_string(),
            JsonSchema::string(Some(
                "MCP server name exactly as configured, supplied by the user, retained evidence, or resource discovery. Listing is not required for a known identity."
                    .to_string(),
            )),
        ),
        (
            "uri".to_string(),
            JsonSchema::string(Some(
                "Resource URI supplied by the user, retained evidence, or resource discovery. For a known uriTemplate, fill every required variable to produce a concrete URI."
                    .to_string(),
            )),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: "read_mcp_resource".to_string(),
        description:
            "Read a specific authorized MCP resource directly when its server and URI are known from the user or retained evidence. List resources or templates only when discovery is necessary; a known template must be instantiated with every required variable. In Code Mode, inspect `contents` directly; printing the entire result shows a bounded preview without encoded blobs. If a retained artifact is present, use read_tool_output for omitted content instead of reading the resource again. A preview row's sourceIndex identifies its original /contents/N path; top-level metadata is at /_meta."
                .to_string(),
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

