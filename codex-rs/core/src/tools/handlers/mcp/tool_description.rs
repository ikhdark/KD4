//! Owns how an MCP tool is described to the model or to tool search.

use codex_mcp::ToolInfo;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_tools::mcp_tool_to_responses_api_tool;
use codex_tools::schema_search_text;

use crate::tools::flat_tool_name;

pub(super) fn mcp_metadata_text(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty()).then_some(text)
}

pub(super) fn create_tool_spec(
    tool_info: &ToolInfo,
    tool_name: &ToolName,
) -> Result<codex_tools::LoadableToolSpec, serde_json::Error> {
    let tool = mcp_tool_to_responses_api_tool(tool_name, &tool_info.tool)?;
    if tool_name.namespace.is_none() {
        return Ok(codex_tools::LoadableToolSpec::Function(tool));
    }
    let description = tool_info
        .namespace_description
        .as_deref()
        .and_then(mcp_metadata_text)
        .map(str::to_string)
        .unwrap_or_default();

    Ok(codex_tools::LoadableToolSpec::Namespace(
        ResponsesApiNamespace {
            name: tool_info.callable_namespace.clone(),
            description,
            tools: vec![ResponsesApiNamespaceTool::Function(tool)],
        },
    ))
}

pub(super) fn build_mcp_search_text(info: &ToolInfo, registered_spec: &ToolSpec) -> String {
    let tool_name = info.canonical_tool_name();
    let mut parts = vec![
        flat_tool_name(&tool_name).into_owned(),
        info.callable_name.clone(),
        info.tool.name.to_string(),
        info.server_name.clone(),
    ];
    for name in [&info.callable_name, info.tool.name.as_ref()] {
        let words = codex_tools::identifier_search_words(name);
        if !parts.contains(&words) {
            parts.push(words);
        }
    }
    parts.extend(
        [
            info.tool.title.as_deref(),
            info.operation_description.as_deref(),
            info.namespace_description.as_deref(),
        ]
        .into_iter()
        .flatten()
        .chain(info.plugin_display_names.iter().map(String::as_str))
        .filter_map(mcp_metadata_text)
        .map(str::to_string),
    );
    if let ToolSpec::Function(tool) = registered_spec {
        parts.push(schema_search_text(&tool.parameters));
    } else if let ToolSpec::Namespace(namespace) = registered_spec {
        for tool in &namespace.tools {
            let ResponsesApiNamespaceTool::Function(tool) = tool;
            parts.push(schema_search_text(&tool.parameters));
        }
    }
    parts.retain(|part| !part.trim().is_empty());
    parts.join(" ")
}
