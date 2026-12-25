//! Owns the reduced definition of an exact match that is too large.

use std::collections::HashSet;

use codex_tools::LoadableToolSpec;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;

fn compact_namespace_description(namespace: impl std::fmt::Display) -> String {
    format!(
        "Compact recovery for an exact tool match in `{namespace}`; the full schema exceeded the tool-search response budget."
    )
}

fn compact_tool_description(
    description: impl std::fmt::Display,
    qualified_name: impl std::fmt::Display,
) -> String {
    format!(
        "{description}\n\nCompact exact-match definition for `{qualified_name}`; verbose schema details were removed to fit the tool-search response budget."
    )
}

pub(in crate::tools::handlers::tool_search) fn compact_exact_match_recovery(
    output: &LoadableToolSpec,
    exact_names: &HashSet<String>,
) -> Option<LoadableToolSpec> {
    match output {
        LoadableToolSpec::Namespace(namespace) => {
            let tools = namespace
                .tools
                .iter()
                .filter_map(|tool| match tool {
                    ResponsesApiNamespaceTool::Function(tool)
                        if exact_names.contains(&tool.name) =>
                    {
                        Some(ResponsesApiNamespaceTool::Function(compact_recovery_tool(
                            tool,
                            &format!("{}.{}", namespace.name, tool.name),
                        )))
                    }
                    ResponsesApiNamespaceTool::Function(_) => None,
                })
                .collect::<Vec<_>>();
            (!tools.is_empty()).then(|| {
                LoadableToolSpec::Namespace(ResponsesApiNamespace {
                    name: namespace.name.clone(),
                    description: compact_namespace_description(&namespace.name),
                    tools,
                })
            })
        }
        LoadableToolSpec::Function(_) => None,
    }
}

fn compact_recovery_tool(tool: &ResponsesApiTool, qualified_name: &str) -> ResponsesApiTool {
    ResponsesApiTool {
        name: tool.name.clone(),
        description: compact_tool_description(&tool.description, qualified_name),
        strict: tool.strict,
        defer_loading: Some(true),
        // Descriptions can specify units, prerequisites, or combinations that
        // JSON Schema cannot express. Budget recovery must not change the call
        // contract; if it still does not fit, the omission path supplies a locator.
        parameters: tool.parameters.clone(),
        output_schema: tool.output_schema.clone().map(|schema| {
            let mut schema = schema.into_value();
            strip_output_schema_descriptions(&mut schema);
            schema.into()
        }),
    }
}

fn strip_output_schema_descriptions(schema: &mut serde_json::Value) {
    let Some(schema) = schema.as_object_mut() else {
        return;
    };
    schema.remove("description");
    // Visit schema positions only: a property named `description` or an
    // object inside `const`, `enum`, or `default` is part of the contract.
    for keyword in [
        "properties",
        "patternProperties",
        "$defs",
        "definitions",
        "dependentSchemas",
        "dependencies",
    ] {
        if let Some(children) = schema
            .get_mut(keyword)
            .and_then(serde_json::Value::as_object_mut)
        {
            for child in children.values_mut() {
                strip_output_schema_descriptions(child);
            }
        }
    }
    for keyword in [
        "items",
        "prefixItems",
        "additionalItems",
        "additionalProperties",
        "unevaluatedItems",
        "unevaluatedProperties",
        "contains",
        "propertyNames",
        "not",
        "if",
        "then",
        "else",
        "anyOf",
        "oneOf",
        "allOf",
    ] {
        if let Some(child) = schema.get_mut(keyword) {
            if let Some(children) = child.as_array_mut() {
                for child in children {
                    strip_output_schema_descriptions(child);
                }
            } else {
                strip_output_schema_descriptions(child);
            }
        }
    }
}
