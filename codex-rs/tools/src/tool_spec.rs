use crate::FreeformTool;
use crate::JsonSchema;
use crate::LoadableToolSpec;
use crate::ResponsesApiNamespace;
use crate::ResponsesApiTool;
use crate::ToolName;
use serde::Serialize;
use serde_json::Value;

/// When serialized as JSON, this produces a valid "Tool" in the OpenAI
/// Responses API.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type")]
pub enum ToolSpec {
    #[serde(rename = "function")]
    Function(ResponsesApiTool),
    #[serde(rename = "namespace")]
    Namespace(ResponsesApiNamespace),
    #[serde(rename = "tool_search")]
    ToolSearch {
        execution: String,
        description: String,
        parameters: JsonSchema,
    },
    #[serde(rename = "custom")]
    Freeform(FreeformTool),
}

impl ToolSpec {
    /// Input contract for one exact callable, before any provider-only projection.
    pub fn input_schema_for(&self, name: &ToolName) -> Option<Value> {
        let parameters = match self {
            Self::Function(tool) if name == &ToolName::plain(tool.name.clone()) => {
                &tool.parameters
            }
            Self::Namespace(namespace)
                if name.namespace.as_deref() == Some(namespace.name.as_str()) =>
            {
                let tool = namespace.tools.iter().find_map(|tool| match tool {
                    crate::ResponsesApiNamespaceTool::Function(tool) if tool.name == name.name => {
                        Some(tool)
                    }
                    _ => None,
                })?;
                &tool.parameters
            }
            Self::ToolSearch { parameters, .. } if name == &ToolName::plain("tool_search") => {
                parameters
            }
            _ => return None,
        };
        #[expect(
            clippy::expect_used,
            reason = "JsonSchema contains only JSON values and string-keyed maps"
        )]
        Some(serde_json::to_value(parameters).expect("tool input schemas serialize"))
    }

    /// Version input for one callable, not the provider's loading/visibility surface.
    /// Preserve guidance, constraints, defaults, literal arrays and grammar; only
    /// normalize known serialization noise at schema positions.
    pub fn effective_callable_contract(
        &self,
        name: &ToolName,
        input_schema: Option<&Value>,
    ) -> Option<Value> {
        if let Self::Namespace(namespace) = self {
            if name.namespace.as_deref() != Some(namespace.name.as_str()) {
                return None;
            }
            let mut matches = namespace.tools.iter().filter_map(|member| {
                let crate::ResponsesApiNamespaceTool::Function(tool) = member;
                (tool.name == name.name).then_some((member, tool))
            });
            let (member, tool) = matches.next()?;
            let mut first = input_schema.map_or_else(
                || Self::serialized_contract(member),
                |schema| Self::function_contract_with_parameters(tool, schema),
            );
            Self::add_output_schema(&mut first, tool);
            let first = Self::normalize_effective_callable(first);
            // If an unmerged namespace declares the same name twice, the
            // previous contract retained both and applied the override only to
            // the first. Do not serialize children with any other name.
            let children = std::iter::once(first)
                .chain(matches.map(|(member, tool)| {
                    let mut child = Self::serialized_contract(member);
                    Self::add_output_schema(&mut child, tool);
                    crate::json_schema::canonical_json(child)
                }))
                .collect();
            let mut contract = serde_json::json!({
                "description": namespace.description,
                "name": namespace.name,
                "tools": null,
                "type": "namespace",
            });
            contract["tools"] = Value::Array(children);
            return Some(contract);
        }

        if name.namespace.is_some() || name.name != self.name() {
            return None;
        }
        let mut value = match (self, input_schema) {
            (Self::Function(tool), Some(schema)) => Self::function_contract_with_parameters(tool, schema),
            (Self::ToolSearch { execution, description, .. }, Some(schema)) => serde_json::json!({
                "type": "tool_search", "execution": execution, "description": description,
                "parameters": schema,
            }),
            _ => Self::serialized_contract(self),
        };
        if let Self::Function(tool) = self {
            Self::add_output_schema(&mut value, tool);
        }
        Some(Self::normalize_effective_callable(value))
    }

    fn function_contract_with_parameters(tool: &ResponsesApiTool, parameters: &Value) -> Value {
        // The effective contract excludes the provider-only defer_loading field.
        serde_json::json!({
            "type": "function", "name": tool.name, "description": tool.description,
            "strict": tool.strict, "parameters": parameters,
        })
    }

    fn normalize_effective_callable(mut value: Value) -> Value {
        let Value::Object(fields) = &mut value else {
            return crate::json_schema::canonical_json(value);
        };
        fields.remove("defer_loading");
        for (key, field) in fields.iter_mut() {
            match key.as_str() {
                "parameters" => {
                    let schema = std::mem::take(field);
                    *field = crate::json_schema::canonical_schema(schema);
                }
                // ToolOutputSchema::to_value already returns a canonical schema.
                "output_schema" => {}
                _ => field.sort_all_objects(),
            }
        }
        fields.sort_keys();
        value
    }

    fn serialized_contract(tool: &impl Serialize) -> Value {
        #[expect(
            clippy::expect_used,
            reason = "ToolSpec and its schema serializers contain only JSON values and string-keyed maps"
        )]
        serde_json::to_value(tool).expect("tool specs serialize")
    }

    fn add_output_schema(value: &mut Value, tool: &ResponsesApiTool) {
        if let Some(output) = &tool.output_schema {
            value["output_schema"] = output.to_value();
        }
    }

    /// Complete callable contract, distinct from the Responses wire schema.
    pub fn callable_contract(&self) -> Value {
        let mut value = Self::serialized_contract(self);
        match self {
            Self::Function(tool) => Self::add_output_schema(&mut value, tool),
            Self::Namespace(namespace) => {
                #[expect(
                    clippy::expect_used,
                    reason = "The derived ResponsesApiNamespace serializer always emits its Vec tools field as an array"
                )]
                let children = value["tools"].as_array_mut().expect("namespace tools");
                for (child, tool) in children.iter_mut().zip(&namespace.tools) {
                    let crate::ResponsesApiNamespaceTool::Function(tool) = tool;
                    Self::add_output_schema(child, tool);
                }
            }
            _ => {}
        }
        crate::json_schema::canonical_json(value)
    }

    pub fn name(&self) -> &str {
        match self {
            ToolSpec::Function(tool) => tool.name.as_str(),
            ToolSpec::Namespace(namespace) => namespace.name.as_str(),
            ToolSpec::ToolSearch { .. } => "tool_search",
            ToolSpec::Freeform(tool) => tool.name.as_str(),
        }
    }

    /// Returns every callable identity declared by this model-visible spec.
    ///
    /// Namespace containers declare one callable identity per nested tool. A
    /// registered runtime is expected to expose exactly one of these names,
    /// while merged specs may expose more than one.
    pub fn callable_tool_names(&self) -> Vec<ToolName> {
        match self {
            ToolSpec::Function(tool) => vec![ToolName::plain(tool.name.clone())],
            ToolSpec::Namespace(namespace) => namespace
                .tools
                .iter()
                .map(|tool| match tool {
                    crate::ResponsesApiNamespaceTool::Function(tool) => {
                        ToolName::namespaced(namespace.name.clone(), tool.name.clone())
                    }
                })
                .collect(),
            ToolSpec::ToolSearch { .. } => vec![ToolName::plain("tool_search")],
            ToolSpec::Freeform(tool) => vec![ToolName::plain(tool.name.clone())],
        }
    }

    /// Returns the callable identity when this spec declares exactly one.
    pub fn sole_callable_tool_name(&self) -> Option<ToolName> {
        match self {
            ToolSpec::Namespace(namespace) => match namespace.tools.as_slice() {
                [crate::ResponsesApiNamespaceTool::Function(tool)] => Some(ToolName::namespaced(
                    namespace.name.clone(),
                    tool.name.clone(),
                )),
                _ => None,
            },
            _ => Some(ToolName::plain(self.name())),
        }
    }
}

impl From<LoadableToolSpec> for ToolSpec {
    fn from(value: LoadableToolSpec) -> Self {
        match value {
            LoadableToolSpec::Function(tool) => ToolSpec::Function(tool),
            LoadableToolSpec::Namespace(namespace) => ToolSpec::Namespace(namespace),
        }
    }
}

/// Returns JSON values that are compatible with Function Calling in the
/// Responses API:
/// https://platform.openai.com/docs/guides/function-calling?api-mode=responses
pub fn create_tools_json_for_responses_api(
    tools: &[ToolSpec],
) -> Result<Vec<Value>, serde_json::Error> {
    let mut tools_json = Vec::new();

    for tool in tools {
        let json = serde_json::to_value(tool)?;
        tools_json.push(json);
    }

    Ok(tools_json)
}
