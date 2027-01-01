//! Build separate retrieval and activation text for registered tool contracts.

use crate::LoadableToolSpec;
use crate::ResponsesApiNamespaceTool;
use crate::ResponsesApiTool;
use crate::ToolSearchSourceInfo;
use crate::ToolSpec;
use crate::code_mode_name_for_tool_name;
use crate::default_namespace_description;
use std::sync::Arc;

mod activation;
mod schema;

use activation::append_activation_description;
use schema::append_schema_search_text;
pub use schema::schema_search_text;

#[derive(Clone, PartialEq)]
pub struct ToolSearchEntry {
    pub search_text: String,
    /// Operation-specific provider title, not connector or namespace prose.
    pub callable_title: Option<String>,
    /// For annotated contracts, use the original operation text (even when
    /// empty) instead of generated provenance and schema reconstruction advice.
    pub operation_description: Option<String>,
    /// Additional source identities, never evidence of a callable by themselves.
    pub source_labels: Vec<String>,
    pub tool_names: Vec<String>,
    pub output: Arc<LoadableToolSpec>,
    /// Shared MCP definitions are normalized only after selection; owned entries already are.
    pub normalize_on_selection: bool,
}

impl ToolSearchEntry {
    /// Positive evidence for one namespace member, without copying its schema.
    pub fn callable_function_search_text(tool: &ResponsesApiTool) -> String {
        let mut parts = String::new();
        append_function_search_text(tool, &mut parts, Some(&tool.description));
        parts
    }

    /// Callable evidence excludes connector and namespace boilerplate. Shared
    /// metadata remains in search_text for discovery, not action activation.
    pub fn callable_search_text(&self) -> String {
        let mut parts = String::new();
        if let Some(title) = &self.callable_title {
            let tool_name = match self.output.as_ref() {
                LoadableToolSpec::Function(tool) => Some(tool.name.as_str()),
                LoadableToolSpec::Namespace(namespace) => match namespace.tools.as_slice() {
                    [ResponsesApiNamespaceTool::Function(tool)] => Some(tool.name.as_str()),
                    _ => None,
                },
            };
            append_activation_description(title, &mut parts, tool_name);
        }
        let mut append_operation = |tool: &ResponsesApiTool| {
            let description = self.operation_description.as_deref().unwrap_or(&tool.description);
            append_function_search_text(tool, &mut parts, Some(description));
        };
        match self.output.as_ref() {
            LoadableToolSpec::Function(tool) => append_operation(tool),
            LoadableToolSpec::Namespace(namespace) => {
                for ResponsesApiNamespaceTool::Function(tool) in &namespace.tools {
                    append_operation(tool);
                }
            }
        }
        parts
    }


    /// Normalize a selected callable without cloning unrelated namespace children.
    pub fn normalize_output(&self, mut output: LoadableToolSpec) -> LoadableToolSpec {
        if self.normalize_on_selection {
            match &mut output {
                LoadableToolSpec::Function(tool) => {
                    tool.defer_loading = Some(true);
                    tool.output_schema = None;
                }
                LoadableToolSpec::Namespace(namespace) => {
                    if namespace.description.trim().is_empty() {
                        namespace.description = default_namespace_description(&namespace.name);
                    }
                    for tool in &mut namespace.tools {
                        let ResponsesApiNamespaceTool::Function(tool) = tool;
                        tool.defer_loading = Some(true);
                        tool.output_schema = None;
                    }
                }
            }
        }
        output
    }
}

#[derive(Clone, PartialEq)]
pub struct ToolSearchInfo {
    pub entry: ToolSearchEntry,
    pub source_info: Option<ToolSearchSourceInfo>,
}

impl ToolSearchInfo {
    pub fn from_shared_spec(
        mut search_text: String,
        output: Arc<LoadableToolSpec>,
        source_info: Option<ToolSearchSourceInfo>,
    ) -> Self {
        let tool_names = tool_names(&output);
        match output.as_ref() {
            LoadableToolSpec::Function(tool) => append_output_search_text(tool, &mut search_text),
            LoadableToolSpec::Namespace(namespace) => {
                for ResponsesApiNamespaceTool::Function(tool) in &namespace.tools {
                    append_output_search_text(tool, &mut search_text);
                }
            }
        }
        Self {
            entry: ToolSearchEntry {
                search_text,
                callable_title: None,
                operation_description: None,
                source_labels: Vec::new(),
                tool_names,
                output,
                normalize_on_selection: true,
            },
            source_info,
        }
    }

    pub fn from_tool_spec(
        spec: &ToolSpec,
        source_info: Option<ToolSearchSourceInfo>,
    ) -> Option<Self> {
        let search_text = default_tool_search_text(spec)?;
        Self::from_spec(search_text, spec, source_info)
    }

    pub fn from_spec(
        mut search_text: String,
        spec: &ToolSpec,
        source_info: Option<ToolSearchSourceInfo>,
    ) -> Option<Self> {
        let output = match spec {
            ToolSpec::Function(tool) => {
                append_output_search_text(tool, &mut search_text);
                LoadableToolSpec::Function(search_function(tool))
            }
            ToolSpec::Namespace(namespace) => {
                for ResponsesApiNamespaceTool::Function(tool) in &namespace.tools {
                    append_output_search_text(tool, &mut search_text);
                }
                LoadableToolSpec::Namespace(crate::ResponsesApiNamespace {
                    name: namespace.name.clone(),
                    description: if namespace.description.trim().is_empty() {
                        default_namespace_description(&namespace.name)
                    } else {
                        namespace.description.clone()
                    },
                    tools: namespace
                        .tools
                        .iter()
                        .map(|tool| {
                            let ResponsesApiNamespaceTool::Function(tool) = tool;
                            ResponsesApiNamespaceTool::Function(search_function(tool))
                        })
                        .collect(),
                })
            }
            ToolSpec::ToolSearch { .. } | ToolSpec::Freeform(_) => {
                return None;
            }
        };

        Some(Self {
            entry: ToolSearchEntry {
                search_text,
                callable_title: None,
                operation_description: None,
                source_labels: Vec::new(),
                tool_names: tool_names(&output),
                output: Arc::new(output),
                normalize_on_selection: false,
            },
            source_info,
        })
    }
}

// Search results own their callable input contract, but never need a copy of
// the runtime-only output schema.
fn search_function(tool: &ResponsesApiTool) -> ResponsesApiTool {
    ResponsesApiTool {
        name: tool.name.clone(),
        description: tool.description.clone(),
        strict: tool.strict,
        defer_loading: Some(true),
        parameters: tool.parameters.clone(),
        output_schema: None,
    }
}

fn tool_names(spec: &LoadableToolSpec) -> Vec<String> {
    spec.callable_tool_names()
        .into_iter()
        .map(|tool_name| tool_name.name)
        .collect()
}

fn default_tool_search_text(spec: &ToolSpec) -> Option<String> {
    let mut parts = String::new();
    match spec {
        ToolSpec::Function(tool) => append_function_search_text(tool, &mut parts, None),
        ToolSpec::Namespace(namespace) => {
            if !namespace.tools.is_empty() {
                push_search_part(&mut parts, &namespace.name);
                push_search_part(&mut parts, &namespace.description);
            }
            for ResponsesApiNamespaceTool::Function(tool) in &namespace.tools {
                append_namespace_member_search_text(&namespace.name, tool, &mut parts);
            }
        }
        ToolSpec::ToolSearch { .. } | ToolSpec::Freeform(_) => {
            return None;
        }
    }
    Some(parts)
}

pub fn namespace_member_search_text(
    namespace: &str,
    description: &str,
    tool: &ResponsesApiTool,
) -> String {
    let mut parts = String::new();
    push_search_part(&mut parts, namespace);
    push_search_part(&mut parts, description);
    append_namespace_member_search_text(namespace, tool, &mut parts);
    parts
}

fn append_namespace_member_search_text(
    namespace: &str,
    tool: &ResponsesApiTool,
    parts: &mut String,
) {
    push_search_part(
        parts,
        &code_mode_name_for_tool_name(&crate::ToolName::namespaced(namespace, tool.name.clone())),
    );
    append_function_search_text(tool, parts, None);
}

fn append_function_search_text(
    tool: &ResponsesApiTool,
    parts: &mut String,
    activation_description: Option<&str>,
) {
    push_search_part(parts, &tool.name);
    let words = identifier_search_words(&tool.name);
    // Only de-duplicate retrieval text; keep the existing callable-length input to BM25.
    if activation_description.is_some() || words != tool.name {
        push_search_part(parts, &words);
    }
    if let Some(description) = activation_description {
        append_activation_description(description, parts, Some(&tool.name));
    } else {
        push_search_part(parts, &tool.description);
    }
    append_schema_search_text(&tool.parameters, parts, activation_description.map(|_| tool.name.as_str()));
}

fn append_output_search_text(tool: &ResponsesApiTool, parts: &mut String) {
    let Some(schema) = &tool.output_schema else {
        return;
    };
    let start = parts.len();
    // Filter overlong names before filling the bounded lexical prefix.
    for name in schema.search_field_names(64, 256) {
        let words = identifier_search_words(name);
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let add_words = !words.is_empty() && words != name;
        let bytes = name.len()
            + usize::from(!parts.is_empty())
            + if add_words { words.len() + 1 } else { 0 };
        if parts.len() - start + bytes > 2048 {
            break;
        }
        push_search_part(parts, name);
        if add_words {
            push_search_part(parts, &words);
        }
    }
}

/// Capability words supplement, but never replace, exact callable identities.
pub fn identifier_search_words(identifier: &str) -> String {
    let chars = identifier.chars().collect::<Vec<_>>();
    let mut words = String::new();
    for (index, ch) in chars.iter().copied().enumerate() {
        if !ch.is_alphanumeric() {
            if !words.is_empty() && !words.ends_with(' ') {
                words.push(' ');
            }
            continue;
        }
        let previous = index.checked_sub(1).map(|index| chars[index]);
        let boundary = ch.is_uppercase()
            && previous.is_some_and(|previous| {
                previous.is_lowercase()
                    || previous.is_numeric()
                    || (previous.is_uppercase()
                        && chars.get(index + 1).is_some_and(|next| next.is_lowercase()))
            });
        if boundary && !words.ends_with(' ') {
            words.push(' ');
        }
        words.extend(ch.to_lowercase());
    }
    words.trim_end().to_string()
}

fn push_search_part(parts: &mut String, part: &str) {
    let part = part.trim();
    if !part.is_empty() {
        if !parts.is_empty() {
            parts.push(' ');
        }
        parts.push_str(part);
    }
}
