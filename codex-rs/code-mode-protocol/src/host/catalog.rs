use std::borrow::Cow;
use std::sync::Arc;

use codex_protocol::ToolName;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;

use crate::CodeModeToolKind;
use crate::ToolDefinition;

/// The V1 wire representation of a tool's stable name.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireToolName {
    pub name: String,
    pub namespace: Option<String>,
}

impl From<ToolName> for WireToolName {
    fn from(value: ToolName) -> Self {
        Self {
            name: value.name,
            namespace: value.namespace,
        }
    }
}

impl From<WireToolName> for ToolName {
    fn from(value: WireToolName) -> Self {
        Self::new(value.namespace, value.name)
    }
}

/// The tool invocation shape supported by protocol V1.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WireToolKind {
    Function,
    Freeform,
}

impl From<CodeModeToolKind> for WireToolKind {
    fn from(value: CodeModeToolKind) -> Self {
        match value {
            CodeModeToolKind::Function => Self::Function,
            CodeModeToolKind::Freeform => Self::Freeform,
        }
    }
}

impl From<WireToolKind> for CodeModeToolKind {
    fn from(value: WireToolKind) -> Self {
        match value {
            WireToolKind::Function => Self::Function,
            WireToolKind::Freeform => Self::Freeform,
        }
    }
}

/// A V1 tool definition embedded in an execute request.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireToolDefinition {
    pub name: String,
    pub tool_name: WireToolName,
    pub description: std::sync::Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace_description: Option<std::sync::Arc<str>>,
    pub kind: WireToolKind,
    pub input_schema: Option<JsonValue>,
    pub output_schema: Option<JsonValue>,
    /// Default for this tool only; an explicit per-call timeout takes precedence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_timeout_ms: Option<u64>,
}

// V1 hosts reject unknown fields. Keep namespace guidance embedded in the
// existing description until a capability negotiates the structured field.
fn embedded_namespace_description<'a>(
    description: &'a str,
    namespace_description: Option<&str>,
) -> Cow<'a, str> {
    if let Some(guidance) = namespace_description.map(str::trim).filter(|text| !text.is_empty()) {
        let guidance = if guidance.contains('\u{1e}') {
            Cow::Owned(guidance.replace('\u{1e}', " "))
        } else {
            Cow::Borrowed(guidance)
        };
        if !description
            .strip_prefix(guidance.as_ref())
            .is_some_and(|rest| rest.starts_with("\n\n"))
        {
            return Cow::Owned(format!("{guidance}\n\n{description}"));
        }
    }
    Cow::Borrowed(description)
}

impl From<ToolDefinition> for WireToolDefinition {
    fn from(value: ToolDefinition) -> Self {
        let description = match embedded_namespace_description(&value.description, value.namespace_description.as_deref()) {
            Cow::Owned(text) => text.into(),
            Cow::Borrowed(_) => Arc::clone(&value.description),
        };
        Self {
            name: value.name,
            tool_name: value.tool_name.into(),
            description,
            namespace_description: None,
            kind: value.kind.into(),
            input_schema: value.input_schema,
            output_schema: value.output_schema,
            default_timeout_ms: value.default_timeout_ms,
        }
    }
}

impl From<WireToolDefinition> for ToolDefinition {
    fn from(value: WireToolDefinition) -> Self {
        let description = match embedded_namespace_description(
            &value.description,
            value.namespace_description.as_deref(),
        ) {
            Cow::Owned(text) => text.into(),
            Cow::Borrowed(_) => Arc::clone(&value.description),
        };
        Self {
            name: value.name,
            tool_name: value.tool_name.into(),
            description,
            namespace_description: value.namespace_description,
            kind: value.kind.into(),
            input_schema: value.input_schema,
            output_schema: value.output_schema,
            default_timeout_ms: value.default_timeout_ms,
        }
    }
}

#[derive(PartialEq, Serialize)]
struct WireToolNameRef<'a> {
    name: &'a str,
    namespace: Option<&'a str>,
}

#[derive(PartialEq, Serialize)]
struct WireToolDefinitionRef<'a> {
    name: &'a str,
    tool_name: WireToolNameRef<'a>,
    description: Cow<'a, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace_description: Option<&'a str>,
    kind: WireToolKind,
    input_schema: &'a Option<JsonValue>,
    output_schema: &'a Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_timeout_ms: Option<u64>,
}

impl<'a> From<&'a ToolDefinition> for WireToolDefinitionRef<'a> {
    fn from(value: &'a ToolDefinition) -> Self {
        Self {
            name: &value.name,
            tool_name: WireToolNameRef {
                name: &value.tool_name.name,
                namespace: value.tool_name.namespace.as_deref(),
            },
            description: embedded_namespace_description(
                &value.description,
                value.namespace_description.as_deref(),
            ),
            namespace_description: None,
            kind: value.kind.into(),
            input_schema: &value.input_schema,
            output_schema: &value.output_schema,
            default_timeout_ms: value.default_timeout_ms,
        }
    }
}

impl<'a> From<&'a WireToolDefinition> for WireToolDefinitionRef<'a> {
    fn from(value: &'a WireToolDefinition) -> Self {
        Self {
            name: &value.name,
            tool_name: WireToolNameRef {
                name: &value.tool_name.name,
                namespace: value.tool_name.namespace.as_deref(),
            },
            description: Cow::Borrowed(&value.description),
            namespace_description: value.namespace_description.as_deref(),
            kind: value.kind,
            input_schema: &value.input_schema,
            output_schema: &value.output_schema,
            default_timeout_ms: value.default_timeout_ms,
        }
    }
}

/// Tool definitions carried by a V1 execute request. Incoming frames own their
/// decoded values; outgoing frames serialize a borrowed view of a shared catalog.
#[derive(Clone, Debug)]
pub enum WireToolDefinitions {
    Received(Vec<WireToolDefinition>),
    Shared(Arc<[ToolDefinition]>),
}

impl WireToolDefinitions {
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Received(tools) => tools.is_empty(),
            Self::Shared(tools) => tools.is_empty(),
        }
    }

    pub(super) fn into_runtime(self) -> Arc<[ToolDefinition]> {
        match self {
            Self::Received(tools) => tools.into_iter().map(Into::into).collect(),
            Self::Shared(tools) if tools.iter().all(|tool| tool.namespace_description.is_none()) => {
                tools
            }
            // In-memory round trips (without a frame) must still apply the
            // same V1 compatibility conversion as real serialization.
            Self::Shared(tools) => tools
                .iter()
                .cloned()
                .map(|tool| WireToolDefinition::from(tool).into())
                .collect(),
        }
    }
}

impl Default for WireToolDefinitions {
    fn default() -> Self {
        Self::Received(Vec::new())
    }
}

impl From<Vec<WireToolDefinition>> for WireToolDefinitions {
    fn from(tools: Vec<WireToolDefinition>) -> Self {
        Self::Received(tools)
    }
}

impl Serialize for WireToolDefinitions {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Received(tools) => tools.serialize(serializer),
            Self::Shared(tools) => {
                serializer.collect_seq(tools.iter().map(WireToolDefinitionRef::from))
            }
        }
    }
}

impl<'de> Deserialize<'de> for WireToolDefinitions {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::deserialize(deserializer).map(Self::Received)
    }
}

impl PartialEq for WireToolDefinitions {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Received(a), Self::Received(b)) => a == b,
            (Self::Shared(a), Self::Shared(b)) => Arc::ptr_eq(a, b)
                || a.iter().map(WireToolDefinitionRef::from).eq(b.iter().map(WireToolDefinitionRef::from)),
            (Self::Received(a), Self::Shared(b)) | (Self::Shared(b), Self::Received(a)) =>
                a.iter().map(WireToolDefinitionRef::from).eq(b.iter().map(WireToolDefinitionRef::from)),
        }
    }
}

/// Retained definition-heap charge, independent of wire size. Charge strings
/// and parsed JSON nodes, including excess array capacity and map entry storage.
/// This is an admission weight, not a measurement of allocator or process RSS.
pub fn retained_tool_catalog_bytes(tools: &[ToolDefinition]) -> usize {
    fn json_storage(value: &JsonValue) -> usize {
        use std::mem::size_of;
        match value {
            JsonValue::String(text) => text.capacity(),
            JsonValue::Array(items) => items.iter().fold(
                items.capacity().saturating_mul(size_of::<JsonValue>()),
                |bytes, item| bytes.saturating_add(json_storage(item)),
            ),
            JsonValue::Object(entries) => entries.iter().fold(
                0_usize,
                |bytes, (key, item)| bytes
                    .saturating_add(4 * size_of::<(String, JsonValue)>())
                    .saturating_add(key.capacity())
                    .saturating_add(json_storage(item)),
            ),
            _ => 0,
        }
    }
    tools.iter().fold(
        std::mem::size_of_val(tools),
        |bytes, tool| {
            bytes
                .saturating_add(tool.name.capacity())
                .saturating_add(tool.tool_name.name.capacity())
                .saturating_add(tool.tool_name.namespace.as_ref().map_or(0, String::capacity))
                .saturating_add(tool.description.len())
                .saturating_add(tool.namespace_description.as_ref().map_or(0, |text| text.len()))
                .saturating_add(tool.input_schema.as_ref().map_or(0, json_storage))
                .saturating_add(tool.output_schema.as_ref().map_or(0, json_storage))
        },
    )
}

/// Registers or references the tool catalog for a V1 execute request.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireToolCatalog {
    pub revision: u64,
    /// Registration carries the complete catalog, including an empty catalog.
    /// Otherwise enabled_tools must be empty and the revision must already exist.
    pub register: bool,
}
