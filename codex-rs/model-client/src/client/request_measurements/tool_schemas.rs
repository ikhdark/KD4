//! Attribute embedded tool schemas and identify which tools the model selected.

use std::collections::BTreeSet;

use codex_otel::ModelToolSchemaTelemetry;
use codex_protocol::models::ResponseItem;
use codex_utils_string::approx_tokens_from_byte_count;
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio_util::sync::CancellationToken;

use super::encoding::{ensure_measurement_not_cancelled, serialize_cancellable};

pub(super) fn measure_input_tool_schemas(
    items: &codex_api::ResponsesInput,
    serialized_items: Option<&[&[u8]]>,
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<Vec<ModelToolSchemaTelemetry>> {
    #[derive(Deserialize)]
    struct EncodedSchemas<'a> {
        #[serde(borrow)]
        tools: Vec<&'a RawValue>,
    }

    let mut measured = Vec::new();
    for (item_index, item) in items.iter().enumerate() {
        ensure_measurement_not_cancelled(cancellation)?;
        let tools = match item {
            ResponseItem::AdditionalTools { tools, .. } => tools.as_ref(),
            ResponseItem::ToolSearchOutput { tools, .. } => tools.as_slice(),
            _ => continue,
        };
        let encoded = serialized_items
            .and_then(|items| items.get(item_index))
            .map(|item| serde_json::from_slice::<EncodedSchemas<'_>>(item))
            .transpose()?;
        if encoded
            .as_ref()
            .is_some_and(|encoded| encoded.tools.len() != tools.len())
        {
            return Err(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "encoded input schemas do not match logical schemas",
            )));
        }
        for (index, tool) in tools.iter().enumerate() {
            ensure_measurement_not_cancelled(cancellation)?;
            if codex_tools::LoadableToolSpec::callable_names_from_value(tool).is_none() {
                continue;
            }
            if let Some(encoded) = &encoded {
                measured.extend(measure_tool_schemas_from_encoded(
                    tool,
                    index,
                    encoded.tools[index].get().as_bytes(),
                    cancellation,
                )?);
            } else {
                measured.extend(measure_tool_schemas(
                    tool,
                    index,
                    &serialize_cancellable(tool, cancellation)?,
                    cancellation,
                )?);
            }
        }
    }
    Ok(measured)
}

fn measure_tool_schemas(
    tool: &serde_json::Value,
    index: usize,
    serialized_tool: &[u8],
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<Vec<ModelToolSchemaTelemetry>> {
    let namespace = (tool.get("type").and_then(serde_json::Value::as_str) == Some("namespace"))
        .then(|| tool.get("name").and_then(serde_json::Value::as_str))
        .flatten();
    if let Some(namespace) = namespace
        && let Some(tools) = tool.get("tools").and_then(serde_json::Value::as_array)
    {
        return tools
            .iter()
            .enumerate()
            .map(|(nested_index, nested)| {
                ensure_measurement_not_cancelled(cancellation)?;
                let serialized = serialize_cancellable(nested, cancellation)?;
                Ok(measure_leaf_tool_schema_from_encoded(
                    nested,
                    nested_index,
                    Some(namespace),
                    &serialized,
                ))
            })
            .collect();
    }
    Ok(vec![measure_leaf_tool_schema_from_encoded(
        tool,
        index,
        None,
        serialized_tool,
    )])
}

fn measure_tool_schemas_from_encoded(
    tool: &serde_json::Value,
    index: usize,
    serialized_tool: &[u8],
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<Vec<ModelToolSchemaTelemetry>> {
    let namespace = (tool.get("type").and_then(serde_json::Value::as_str) == Some("namespace"))
        .then(|| tool.get("name").and_then(serde_json::Value::as_str))
        .flatten();
    if let Some(namespace) = namespace
        && let Some(tools) = tool.get("tools").and_then(serde_json::Value::as_array)
    {
        #[derive(Deserialize)]
        struct EncodedNamespace<'a> {
            #[serde(borrow)]
            tools: Vec<&'a RawValue>,
        }

        let encoded_namespace: EncodedNamespace<'_> = serde_json::from_slice(serialized_tool)?;
        if tools.len() != encoded_namespace.tools.len() {
            return Err(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "encoded namespace tools do not match logical tools",
            )));
        }
        return tools
            .iter()
            .zip(encoded_namespace.tools)
            .enumerate()
            .map(|(nested_index, (nested, serialized_nested))| {
                ensure_measurement_not_cancelled(cancellation)?;
                Ok(measure_leaf_tool_schema_from_encoded(
                    nested,
                    nested_index,
                    Some(namespace),
                    serialized_nested.get().as_bytes(),
                ))
            })
            .collect();
    }
    Ok(vec![measure_leaf_tool_schema_from_encoded(
        tool,
        index,
        None,
        serialized_tool,
    )])
}

fn measure_leaf_tool_schema_from_encoded(
    tool: &serde_json::Value,
    index: usize,
    namespace: Option<&str>,
    serialized: &[u8],
) -> ModelToolSchemaTelemetry {
    let name = tool
        .get("name")
        .and_then(serde_json::Value::as_str)
        .or_else(|| tool.get("type").and_then(serde_json::Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| format!("tool_{index}"));
    ModelToolSchemaTelemetry {
        name,
        namespace: namespace.map(str::to_string),
        serialized_bytes: u64::try_from(serialized.len()).unwrap_or(u64::MAX),
        approx_tokens: approx_tokens_from_byte_count(serialized.len()),
        selected_by_model: false,
    }
}

#[derive(Default)]
pub(in crate::client) struct SelectedOutputTools(BTreeSet<(Option<String>, String)>);

impl SelectedOutputTools {
    pub(in crate::client) fn record(&mut self, item: &ResponseItem) {
        let key = match item {
            ResponseItem::FunctionCall { name, namespace, .. }
            | ResponseItem::CustomToolCall { name, namespace, .. } => Some((namespace.clone(), name.clone())),
            ResponseItem::ToolSearchCall { .. } => Some((None, "tool_search".to_string())),
            ResponseItem::ImageGenerationCall { .. } => Some((None, "image_generation".to_string())),
            _ => None,
        };
        if let Some(key) = key {
            self.0.insert(key);
        }
    }
}

pub(in crate::client) fn selected_tool_schema_breakdown(
    schemas: &[ModelToolSchemaTelemetry],
    selected: &SelectedOutputTools,
) -> Vec<ModelToolSchemaTelemetry> {
    let selected = &selected.0;
    schemas
        .iter()
        .cloned()
        .map(|mut schema| {
            schema.selected_by_model = selected
                .contains(&(schema.namespace.clone(), schema.name.clone()))
                || (schema.namespace.is_none()
                    && selected.iter().any(|(namespace, name)| {
                        namespace.is_none()
                            && name == "image_generation"
                            && schema.name.starts_with("image_generation")
                    }));
            schema
        })
        .collect()
}
