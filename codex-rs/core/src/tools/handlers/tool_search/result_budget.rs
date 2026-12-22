use std::collections::HashMap;
use std::collections::HashSet;
use std::io::Write;

use codex_tools::LoadableToolSpec;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;

use super::MAX_TOOL_SEARCH_CACHE_ENTRY_BYTES;
use super::MAX_TOOL_SEARCH_RESULT_BYTES;
use super::ToolSearchQueryKey;
use super::ToolSearchResult;

pub(super) struct ToolSearchResultBuilder {
    tools: Vec<LoadableToolSpec>,
    namespace_indexes: HashMap<String, usize>,
    // Maintain the exact compact JSON size incrementally; an empty array is two bytes.
    encoded_len: usize,
}

impl ToolSearchResultBuilder {
    pub(super) fn new() -> Self {
        Self {
            tools: Vec::new(),
            namespace_indexes: HashMap::new(),
            encoded_len: 2,
        }
    }

    pub(super) fn try_push(&mut self, candidate: &LoadableToolSpec) -> bool {
        let mut next_len = self.encoded_len;
        if let LoadableToolSpec::Namespace(namespace) = candidate
            && let Some(&index) = self.namespace_indexes.get(&namespace.name)
        {
            let LoadableToolSpec::Namespace(existing) = &mut self.tools[index] else {
                unreachable!("namespace index must point to a namespace");
            };
            let mut has_tools = !existing.tools.is_empty();
            for tool in &namespace.tools {
                let Some(len) = appended_len(next_len, has_tools, tool) else {
                    return false;
                };
                next_len = len;
                has_tools = true;
            }
            // A rejected candidate must leave both the namespace and its byte accounting intact.
            existing.tools.extend(namespace.tools.iter().cloned());
        } else {
            let Some(len) = appended_len(next_len, !self.tools.is_empty(), candidate) else {
                return false;
            };
            next_len = len;
            let index = self.tools.len();
            self.tools.push(candidate.clone());
            if let LoadableToolSpec::Namespace(namespace) = candidate {
                self.namespace_indexes.insert(namespace.name.clone(), index);
            }
        }
        self.encoded_len = next_len;
        true
    }

    pub(super) fn finish(self) -> (Vec<LoadableToolSpec>, usize) {
        (self.tools, self.encoded_len)
    }
}

struct ByteBudgetWriter {
    remaining: usize,
    written: usize,
}

impl ByteBudgetWriter {
    fn new(limit: usize) -> Self {
        Self {
            remaining: limit,
            written: 0,
        }
    }
}

impl Write for ByteBudgetWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.remaining {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                "tool search serialization exceeds its byte budget",
            ));
        }
        self.remaining -= buf.len();
        self.written += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn appended_len(current: usize, needs_separator: bool, value: &impl serde::Serialize) -> Option<usize> {
    let start = current.checked_add(usize::from(needs_separator))?;
    let mut writer = ByteBudgetWriter::new(MAX_TOOL_SEARCH_RESULT_BYTES.checked_sub(start)?);
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(start + writer.written)
}

pub(super) fn serialize_loadable_tools(tools: &[LoadableToolSpec]) -> Vec<serde_json::Value> {
    tools
        .iter()
        .map(|tool| {
            serde_json::to_value(tool).unwrap_or_else(|err| {
                serde_json::Value::String(crate::tools::context::ToolSearchOutput::serialization_error(err))
            })
        })
        .collect()
}

pub(super) fn compact_exact_match_recovery(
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
                    description: format!(
                        "Compact recovery for an exact tool match in `{}`; the full schema exceeded the tool-search response budget.",
                        namespace.name
                    ),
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
        description: format!(
            "{}\n\nCompact exact-match definition for `{qualified_name}`; verbose schema details were removed to fit the tool-search response budget.",
            tool.description
        ),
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

pub(super) fn tool_search_cache_entry_fits_budget(
    key: &ToolSearchQueryKey,
    result: &ToolSearchResult,
) -> bool {
    // Both representations are retained. Activation names can exceed the response
    // budget when even a compact exact match is too large to return.
    let Some(remaining) = result
        .encoded_tools_len
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(key.query.len()))
        .and_then(|bytes| MAX_TOOL_SEARCH_CACHE_ENTRY_BYTES.checked_sub(bytes))
    else {
        return false;
    };
    let mut writer = ByteBudgetWriter::new(remaining);
    if serde_json::to_writer(&mut writer, &result.activation_tools).is_err()
        || serde_json::to_writer(&mut writer, &result.supplemental_tools).is_err()
        || serde_json::to_writer(&mut writer, &result.unactivated_matches).is_err()
        || serde_json::to_writer(&mut writer, &result.unmatched_identifiers).is_err()
    {
        return false;
    }

    // Output schemas are owned by the typed tools but skipped by their serializer.
    let mut schema_fits = |tool: &ResponsesApiTool| {
        serde_json::to_writer(
            &mut writer,
            &tool
                .output_schema
                .as_ref()
                .map(codex_tools::ToolOutputSchema::to_value),
        )
        .is_ok()
    };
    result.tools.iter().all(|tool| match tool {
        LoadableToolSpec::Function(tool) => schema_fits(tool),
        LoadableToolSpec::Namespace(namespace) => namespace.tools.iter().all(|tool| {
            let ResponsesApiNamespaceTool::Function(tool) = tool;
            schema_fits(tool)
        }),
    })
}
