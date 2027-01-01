use crate::ResponsesApiNamespaceTool;
use crate::ToolName;
use crate::ToolSpec;
use codex_code_mode_protocol::CodeModeToolKind;
use codex_code_mode_protocol::FREEFORM_FORMAT_OPENING;
use codex_code_mode_protocol::ToolDefinition as CodeModeToolDefinition;
use serde_json::Value as JsonValue;

/// What a search result tells the model to pass to resolve_tool.
pub const RESOLVE_OMITTED_TOOL_ARGUMENT: &str = "exact activated_omitted_tools name";
const TOOL_SEARCH_RESULT_ACTIVATED_OMITTED_TOOLS_DESCRIPTION: &str =
    "Activated callable names whose schemas were omitted. Resolve these names without repeating the search.";
const TOOL_SEARCH_RESULT_UNACTIVATED_MATCHES_DESCRIPTION: &str =
    "Low-relevance names only, not activated. Refine the query or resolve an exact name.";
const TOOL_SEARCH_RESULT_UNMATCHED_IDENTIFIERS_DESCRIPTION: &str =
    "Query identifiers that are not callable names; these did not restrict the search to a provider.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodeModeToolSearchStatus {
    Completed,
    Incomplete,
    Aborted,
}

impl CodeModeToolSearchStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Incomplete => "incomplete",
            Self::Aborted => "aborted",
        }
    }

    pub const EXECUTION: &'static str = codex_protocol::models::CLIENT_TOOL_EXECUTION;

    pub fn response_item(
        self,
        call_id: String,
        tools: Vec<JsonValue>,
        omitted_result_count: Option<usize>,
    ) -> codex_protocol::models::ResponseInputItem {
        codex_protocol::models::ResponseInputItem::ToolSearchOutput {
            call_id,
            status: self.as_str().to_string(),
            execution: Self::EXECUTION.to_string(),
            tools,
            omitted_result_count,
        }
    }
}

pub fn code_mode_tool_search_result(
    status: CodeModeToolSearchStatus,
    tools: Vec<JsonValue>,
    omitted_result_count: Option<usize>,
) -> JsonValue {
    serde_json::json!({
        "status": status.as_str(),
        "execution": CodeModeToolSearchStatus::EXECUTION,
        "search_complete": matches!(status, CodeModeToolSearchStatus::Completed),
        "tools": tools,
        "omitted_result_count": omitted_result_count,
    })
}

const CODE_MODE_TOOL_SEARCH_RESULT_GUIDANCE: &str =
    "`completed` with `search_complete: true` means this call returned a complete enumeration. \
    `incomplete` remains retryable, including bounded matches or an unavailable catalog even with zero omitted contracts. \
    `reason_codes` distinguishes inventory gaps, scope and missing or omitted matches. \
    `omitted_result_count` counts omitted contracts when known; `aborted` has a null count. \
    Resolve returned or `activated_omitted_tools` names with `resolve_tool(name)`. \
    A returned namespace tool is callable as `resolve_tool(\"<namespace>.<name>\")`.";

pub fn code_mode_tool_search_output_schema() -> serde_json::Value {
    let completed = CodeModeToolSearchStatus::Completed.as_str();
    let incomplete = CodeModeToolSearchStatus::Incomplete.as_str();
    let aborted = CodeModeToolSearchStatus::Aborted.as_str();
    serde_json::json!({
        "type": "object",
        "properties": {
            "status": {
                "type": "string",
                "enum": [completed, incomplete, aborted]
            },
            "execution": { "const": CodeModeToolSearchStatus::EXECUTION },
            "search_complete": { "type": "boolean" },
            "reason_codes": { "type": "array", "items": { "type": "string" } },
            "tools": { "type": "array", "items": { "type": "object" } },
            "activated_omitted_tools": {
                "type": "array",
                "items": { "type": "string" },
                "description": TOOL_SEARCH_RESULT_ACTIVATED_OMITTED_TOOLS_DESCRIPTION
            },
            "unactivated_matches": {
                "type": "array",
                "items": { "type": "string" },
                "description": TOOL_SEARCH_RESULT_UNACTIVATED_MATCHES_DESCRIPTION
            },
            "omitted_result_count": {
                "type": ["integer", "null"],
                "minimum": 0
            },
            "unmatched_identifiers": {
                "type": "array",
                "items": { "type": "string" },
                "description": TOOL_SEARCH_RESULT_UNMATCHED_IDENTIFIERS_DESCRIPTION
            },
            "resolution": {
                "type": "object",
                "properties": {
                    "helper": { "const": "resolve_tool" },
                    "argument": { "const": RESOLVE_OMITTED_TOOL_ARGUMENT }
                },
                "required": ["helper", "argument"],
                "additionalProperties": false
            },
            "exact_name_ambiguity": {
                "type": "object",
                "properties": {
                    "match_count": { "type": "integer", "minimum": 2 },
                    "omitted_alternative_count": { "type": "integer", "minimum": 0 },
                    "qualified_alternatives": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["match_count", "omitted_alternative_count", "qualified_alternatives"],
                "additionalProperties": false
            }
        },
        "required": ["status", "execution", "search_complete", "tools", "omitted_result_count"],
        "oneOf": [
            { "properties": {
                "status": { "const": completed },
                "search_complete": { "const": true },
                "omitted_result_count": { "type": "integer" }
            } },
            { "properties": {
                "status": { "const": incomplete },
                "search_complete": { "const": false },
                "omitted_result_count": { "type": "integer" }
            } },
            { "properties": {
                "status": { "const": aborted },
                "search_complete": { "const": false },
                "omitted_result_count": { "type": "null" },
                "tools": { "maxItems": 0 }
            } }
        ],
        "additionalProperties": false
    })
}

pub fn collect_code_mode_tool_definitions_with_input_schemas<'a>(
    specs: impl IntoIterator<Item = &'a ToolSpec>,
    canonical_input_schemas: &std::collections::HashMap<ToolName, serde_json::Value>,
) -> Vec<CodeModeToolDefinition> {
    let mut tool_definitions = specs
        .into_iter()
        .flat_map(|spec| code_mode_tool_definitions_for_spec(spec, Some(canonical_input_schemas)))
        .collect::<Vec<_>>();
    tool_definitions.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.tool_name.cmp(&right.tool_name))
    });

    tool_definitions
        .into_iter()
        .map(codex_code_mode_protocol::augment_tool_definition)
        .collect()
}

pub fn code_mode_tool_definition_for_spec(spec: &ToolSpec) -> Option<CodeModeToolDefinition> {
    if matches!(spec, ToolSpec::Namespace(namespace) if namespace.tools.len() != 1) {
        return None;
    }
    code_mode_tool_definitions_for_spec(spec, None).into_iter().next()
}

fn code_mode_tool_definitions_for_spec(
    spec: &ToolSpec,
    canonical_input_schemas: Option<&std::collections::HashMap<ToolName, serde_json::Value>>,
) -> Vec<CodeModeToolDefinition> {
    let eligible = codex_code_mode_protocol::is_code_mode_nested_tool;
    let input_schema = |tool_name: &ToolName, parameters: &crate::JsonSchema| {
        // The runtime still validates the authoritative schema.
        canonical_input_schemas
            .and_then(|schemas| schemas.get(tool_name))
            .map(|schema| crate::json_schema::canonical_schema(schema.clone()))
            .or_else(|| serde_json::to_value(parameters).ok())
    };
    let function = |tool: &crate::ResponsesApiTool, tool_name: ToolName, namespace: Option<&str>| {
        let name = code_mode_name_for_tool_name(&tool_name);
        eligible(&name).then(|| CodeModeToolDefinition {
            input_schema: input_schema(&tool_name, &tool.parameters),
            tool_name,
            name,
            description: tool.description.clone().into(),
            kind: CodeModeToolKind::Function,
            namespace_description: namespace.map(str::trim).filter(|s| !s.is_empty()).map(Into::into),
            default_timeout_ms: None,
            output_schema: tool.output_schema.as_ref().map(crate::ToolOutputSchema::to_value),
        })
    };
    match spec {
        ToolSpec::Function(tool) => function(tool, ToolName::plain(tool.name.clone()), None)
            .into_iter()
            .collect(),
        ToolSpec::Freeform(tool) => {
            let tool_name = ToolName::plain(tool.name.clone());
            let name = code_mode_name_for_tool_name(&tool_name);
            if !eligible(&name) {
                return Vec::new();
            }
            vec![CodeModeToolDefinition {
                input_schema: canonical_input_schemas
                    .and_then(|schemas| schemas.get(&tool_name))
                    .map(|schema| crate::json_schema::canonical_schema(schema.clone())),
                tool_name,
                name,
                // Nested disclosure carries the freeform format in prose.
                description: format!(
                    "{}{FREEFORM_FORMAT_OPENING}{} ({})\n{}",
                    tool.description, tool.format.r#type, tool.format.syntax, tool.format.definition
                )
                .into(),
                kind: CodeModeToolKind::Freeform,
                namespace_description: None,
                default_timeout_ms: None,
                output_schema: None,
            }]
        }
        ToolSpec::Namespace(namespace) => namespace
            .tools
            .iter()
            .zip(namespace.callable_tool_names())
            .filter_map(|(tool, tool_name)| {
                let ResponsesApiNamespaceTool::Function(tool) = tool;
                function(tool, tool_name, Some(&namespace.description))
            })
            .collect(),
        ToolSpec::ToolSearch {
            description,
            parameters,
            ..
        } => vec![CodeModeToolDefinition {
            tool_name: ToolName::plain(crate::TOOL_SEARCH_TOOL_NAME),
            name: crate::TOOL_SEARCH_TOOL_NAME.to_string(),
            description: format!(
                "{}\n\n{CODE_MODE_TOOL_SEARCH_RESULT_GUIDANCE}",
                description.trim()
            )
            .into(),
            kind: CodeModeToolKind::Function,
            input_schema: input_schema(&ToolName::plain(crate::TOOL_SEARCH_TOOL_NAME), parameters),
            namespace_description: None,
            default_timeout_ms: None,
            output_schema: Some(code_mode_tool_search_output_schema()),
        }],
    }
}

pub fn code_mode_name_for_tool_name(tool_name: &ToolName) -> String {
    codex_code_mode_protocol::canonical_code_mode_identifier(tool_name)
}
