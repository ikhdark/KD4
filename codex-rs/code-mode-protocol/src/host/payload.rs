use std::borrow::Cow;
use std::num::TryFromIntError;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use codex_protocol::ToolName;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;

use crate::CellId;
use crate::CodeModeNestedToolCall;
use crate::CodeModeToolKind;
use crate::ExecuteRequest;
use crate::FunctionCallOutputContentItem;
use crate::ImageDetail;
use crate::OutputAttribution;
use crate::RuntimeResponse;
use crate::SharedMonotonicNanos;
use crate::ToolDefinition;
use crate::WaitOutcome;
use crate::WaitRequest;
use crate::shared_monotonic_now;

/// A cell identifier with a wire representation owned by protocol V1.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct WireCellId(String);

impl WireCellId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<CellId> for WireCellId {
    fn from(value: CellId) -> Self {
        Self(value.as_str().to_string())
    }
}

impl From<&CellId> for WireCellId {
    fn from(value: &CellId) -> Self {
        Self(value.as_str().to_string())
    }
}

impl From<WireCellId> for CellId {
    fn from(value: WireCellId) -> Self {
        Self::new(value.0)
    }
}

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

    fn into_runtime(self) -> Arc<[ToolDefinition]> {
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

/// The complete execute request shape supported by protocol V1.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireToolCatalog {
    pub revision: u64,
    /// Registration carries the complete catalog, including an empty catalog.
    /// Otherwise enabled_tools must be empty and the revision must already exist.
    pub register: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireExecuteRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<WireToolCatalog>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_path: Option<std::path::PathBuf>,
    pub tool_call_id: String,
    pub enabled_tools: WireToolDefinitions,
    pub source: String,
    pub yield_time_ms: Option<u64>,
    pub max_output_tokens: Option<i32>,
    /// Absent on peers that predate the per-cell nested-tool deadline; the
    /// runtime then falls back to `DEFAULT_TOOL_TIMEOUT_MS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tool_timeout_ms: Option<u64>,
}

impl TryFrom<ExecuteRequest> for WireExecuteRequest {
    type Error = TryFromIntError;

    fn try_from(value: ExecuteRequest) -> Result<Self, Self::Error> {
        let max_output_tokens = value.max_output_tokens.map(i32::try_from).transpose()?;
        Ok(Self {
            catalog: None,
            state_path: value.state_path,
            tool_call_id: value.tool_call_id,
            enabled_tools: WireToolDefinitions::Shared(value.enabled_tools),
            source: value.source,
            yield_time_ms: value.yield_time_ms,
            max_output_tokens,
            default_tool_timeout_ms: value.default_tool_timeout_ms,
        })
    }
}

impl TryFrom<WireExecuteRequest> for ExecuteRequest {
    type Error = TryFromIntError;

    fn try_from(value: WireExecuteRequest) -> Result<Self, Self::Error> {
        let max_output_tokens = value.max_output_tokens.map(usize::try_from).transpose()?;
        Ok(Self {
            state_path: value.state_path,
            tool_call_id: value.tool_call_id,
            enabled_tools: value.enabled_tools.into_runtime(),
            source: value.source,
            yield_time_ms: value.yield_time_ms,
            max_output_tokens,
            default_tool_timeout_ms: value.default_tool_timeout_ms,
        })
    }
}

/// The complete wait request shape supported by protocol V1.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireWaitRequest {
    pub cell_id: WireCellId,
    pub yield_time_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<crate::ReceiptRecovery>,
}

impl From<WaitRequest> for WireWaitRequest {
    fn from(value: WaitRequest) -> Self {
        Self {
            cell_id: value.cell_id.into(),
            yield_time_ms: value.yield_time_ms,
            recovery: value.recovery,
        }
    }
}

impl From<WireWaitRequest> for WaitRequest {
    fn from(value: WireWaitRequest) -> Self {
        Self {
            cell_id: value.cell_id.into(),
            yield_time_ms: value.yield_time_ms,
            recovery: value.recovery,
        }
    }
}

/// Image detail values accepted in a V1 runtime response.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WireImageDetail {
    Auto,
    Low,
    High,
    Original,
}

impl From<ImageDetail> for WireImageDetail {
    fn from(value: ImageDetail) -> Self {
        match value {
            ImageDetail::Auto => Self::Auto,
            ImageDetail::Low => Self::Low,
            ImageDetail::High => Self::High,
            ImageDetail::Original => Self::Original,
        }
    }
}

impl From<WireImageDetail> for ImageDetail {
    fn from(value: WireImageDetail) -> Self {
        match value {
            WireImageDetail::Auto => Self::Auto,
            WireImageDetail::Low => Self::Low,
            WireImageDetail::High => Self::High,
            WireImageDetail::Original => Self::Original,
        }
    }
}

/// One output item emitted by a V1 runtime response.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields, tag = "type", rename_all = "snake_case")]
pub enum WireContentItem {
    InputText {
        text: String,
    },
    AttributedText {
        text: String,
        attribution: OutputAttribution,
    },
    InputImage {
        image_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<WireImageDetail>,
    },
}

impl From<FunctionCallOutputContentItem> for WireContentItem {
    fn from(value: FunctionCallOutputContentItem) -> Self {
        match value {
            FunctionCallOutputContentItem::InputText { text } => Self::InputText { text },
            FunctionCallOutputContentItem::AttributedText { text, attribution } => {
                Self::AttributedText { text, attribution }
            }
            FunctionCallOutputContentItem::InputImage { image_url, detail } => Self::InputImage {
                image_url,
                detail: detail.map(Into::into),
            },
        }
    }
}

impl From<WireContentItem> for FunctionCallOutputContentItem {
    fn from(value: WireContentItem) -> Self {
        match value {
            WireContentItem::InputText { text } => Self::InputText { text },
            WireContentItem::AttributedText { text, attribution } => {
                Self::AttributedText { text, attribution }
            }
            WireContentItem::InputImage { image_url, detail } => Self::InputImage {
                image_url,
                detail: detail.map(Into::into),
            },
        }
    }
}

/// Runtime output returned over the V1 host connection.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum WireRuntimeResponse {
    Yielded {
        cell_id: WireCellId,
        content_items: Vec<WireContentItem>,
    },
    ExplicitYield {
        cell_id: WireCellId,
        content_items: Vec<WireContentItem>,
    },
    Terminated {
        cell_id: WireCellId,
        content_items: Vec<WireContentItem>,
    },
    Result {
        cell_id: WireCellId,
        content_items: Vec<WireContentItem>,
        error_text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_loss: Option<crate::OutputLoss>,
    },
}

impl WireRuntimeResponse {
    /// Keep the exact text when sending to a peer that does not recognize the
    /// attributed-text item type.
    pub fn discard_output_attribution(&mut self) {
        let items = match self {
            Self::Yielded { content_items, .. }
            | Self::ExplicitYield { content_items, .. }
            | Self::Terminated { content_items, .. }
            | Self::Result { content_items, .. } => content_items,
        };
        for item in items {
            if let WireContentItem::AttributedText { text, .. } = item {
                *item = WireContentItem::InputText {
                    text: std::mem::take(text),
                };
            }
        }
    }
}

impl From<RuntimeResponse> for WireRuntimeResponse {
    fn from(value: RuntimeResponse) -> Self {
        match value {
            RuntimeResponse::Yielded {
                cell_id,
                content_items,
            } => Self::Yielded {
                cell_id: cell_id.into(),
                content_items: content_items.into_iter().map(Into::into).collect(),
            },
            RuntimeResponse::ExplicitYield {
                cell_id,
                content_items,
            } => Self::ExplicitYield {
                cell_id: cell_id.into(),
                content_items: content_items.into_iter().map(Into::into).collect(),
            },
            RuntimeResponse::Terminated {
                cell_id,
                content_items,
            } => Self::Terminated {
                cell_id: cell_id.into(),
                content_items: content_items.into_iter().map(Into::into).collect(),
            },
            RuntimeResponse::Result {
                cell_id,
                content_items,
                error_text,
                output_loss,
            } => Self::Result {
                cell_id: cell_id.into(),
                content_items: content_items.into_iter().map(Into::into).collect(),
                error_text,
                output_loss,
            },
        }
    }
}

impl From<WireRuntimeResponse> for RuntimeResponse {
    fn from(value: WireRuntimeResponse) -> Self {
        match value {
            WireRuntimeResponse::Yielded {
                cell_id,
                content_items,
            } => Self::Yielded {
                cell_id: cell_id.into(),
                content_items: content_items.into_iter().map(Into::into).collect(),
            },
            WireRuntimeResponse::ExplicitYield {
                cell_id,
                content_items,
            } => Self::ExplicitYield {
                cell_id: cell_id.into(),
                content_items: content_items.into_iter().map(Into::into).collect(),
            },
            WireRuntimeResponse::Terminated {
                cell_id,
                content_items,
            } => Self::Terminated {
                cell_id: cell_id.into(),
                content_items: content_items.into_iter().map(Into::into).collect(),
            },
            WireRuntimeResponse::Result {
                cell_id,
                content_items,
                error_text,
                output_loss,
            } => Self::Result {
                cell_id: cell_id.into(),
                content_items: content_items.into_iter().map(Into::into).collect(),
                error_text,
                output_loss,
            },
        }
    }
}

/// Whether a waited-for cell remained live in protocol V1.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum WireWaitOutcome {
    LiveCell(WireRuntimeResponse),
    MissingCell(WireRuntimeResponse),
}

impl From<WaitOutcome> for WireWaitOutcome {
    fn from(value: WaitOutcome) -> Self {
        match value {
            WaitOutcome::LiveCell(response) => Self::LiveCell(response.into()),
            WaitOutcome::MissingCell(response) => Self::MissingCell(response.into()),
        }
    }
}

impl From<WireWaitOutcome> for WaitOutcome {
    fn from(value: WireWaitOutcome) -> Self {
        match value {
            WireWaitOutcome::LiveCell(response) => Self::LiveCell(response.into()),
            WireWaitOutcome::MissingCell(response) => Self::MissingCell(response.into()),
        }
    }
}

/// A nested tool invocation sent over the V1 host connection.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireNestedToolCall {
    pub cell_id: WireCellId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    pub runtime_tool_call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub causal_predecessors: Option<Vec<String>>,
    #[serde(default)]
    pub buffered_output_bytes: usize,
    pub tool_name: WireToolName,
    pub tool_kind: WireToolKind,
    /// Omit absent input; a present null remains an explicit tool argument.
    /// Both peers must preserve presence: legacy senders encoded absent input
    /// as null, which cannot be distinguished from an explicit null on receipt.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::runtime::deserialize_present_input"
    )]
    pub input: Option<JsonValue>,
    /// The wrapper deadline as a reading of the machine-wide monotonic clock.
    ///
    /// Both peers run on one machine and read one monotonic source, so the
    /// receiver recovers the sender's own deadline by measuring the offset
    /// against that source at receipt. A wall-clock adjustment in between
    /// cannot move it, and transit time is charged to the budget rather than
    /// refunded. Absent when the platform exposes no shared source, or when the
    /// sending peer predates this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_shared_monotonic_nanos: Option<SharedMonotonicNanos>,
    /// Budget left when the call was sent, used only when no shared monotonic
    /// source is available.
    ///
    /// This deliberately does **not** preserve the original budget: it is
    /// charged from receipt, so transit time goes uncharged and the receiver
    /// may observe slightly longer than the sender's wrapper allows. The
    /// wrapper's hard timeout remains the fallback there, and the reported
    /// cause still comes from whichever origin recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_ms_at_send: Option<u64>,
}

impl From<CodeModeNestedToolCall> for WireNestedToolCall {
    fn from(value: CodeModeNestedToolCall) -> Self {
        let (deadline_shared_monotonic_nanos, remaining_ms_at_send) = value
            .nested_deadline
            .map(encode_nested_deadline)
            .unwrap_or((None, None));
        Self {
            cell_id: value.cell_id.into(),
            parent_tool_call_id: value.parent_tool_call_id,
            runtime_tool_call_id: value.runtime_tool_call_id,
            causal_predecessors: value.causal_predecessors,
            buffered_output_bytes: value.buffered_output_bytes,
            tool_name: value.tool_name.into(),
            tool_kind: value.tool_kind.into(),
            input: value.input,
            deadline_shared_monotonic_nanos,
            remaining_ms_at_send,
        }
    }
}

impl From<WireNestedToolCall> for CodeModeNestedToolCall {
    fn from(value: WireNestedToolCall) -> Self {
        Self {
            cell_id: value.cell_id.into(),
            parent_tool_call_id: value.parent_tool_call_id,
            runtime_tool_call_id: value.runtime_tool_call_id,
            causal_predecessors: value.causal_predecessors,
            buffered_output_bytes: value.buffered_output_bytes,
            tool_name: value.tool_name.into(),
            tool_kind: value.tool_kind.into(),
            input: value.input,
            nested_deadline: decode_nested_deadline(
                value.deadline_shared_monotonic_nanos,
                value.remaining_ms_at_send,
            ),
        }
    }
}

/// Renders a local deadline for transport. Prefers the shared monotonic
/// timeline; the remaining-duration form is only a fallback.
fn encode_nested_deadline(deadline: Instant) -> (Option<SharedMonotonicNanos>, Option<u64>) {
    let pair = bounded_clock_pair(Instant::now, shared_monotonic_now);
    let now = pair.map_or_else(Instant::now, |(now, _)| now);
    let remaining = deadline.saturating_duration_since(now);
    let remaining_ms = u64::try_from(remaining.as_millis()).ok();
    let Some((_, now_nanos)) = pair else {
        return (None, remaining_ms);
    };
    let deadline_nanos = u64::try_from(remaining.as_nanos())
        .ok()
        .and_then(|remaining_nanos| now_nanos.checked_add(remaining_nanos));
    // Always send the fallback too: the receiving peer may be on a platform or
    // build without a shared source even when this one has it.
    (deadline_nanos, remaining_ms)
}

/// Recovers the sender's deadline on this process's own clock.
///
/// The monotonic path charges transit time to the budget. The fallback path
/// does not, and is documented as not preserving the original budget.
fn decode_nested_deadline(
    deadline_shared_monotonic_nanos: Option<SharedMonotonicNanos>,
    remaining_ms_at_send: Option<u64>,
) -> Option<Instant> {
    if let Some(deadline_nanos) = deadline_shared_monotonic_nanos
        && let Some((now, now_nanos)) = bounded_clock_pair(Instant::now, shared_monotonic_now)
    {
        return now.checked_add(Duration::from_nanos(deadline_nanos.saturating_sub(now_nanos)));
    }
    remaining_ms_at_send.and_then(|remaining_ms| Instant::now().checked_add(Duration::from_millis(remaining_ms)))
}

/// Uses the already-shared machine monotonic domain. No receive-relative
/// fallback is admissible for causal evidence.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct WireNestedParentJoin {
    suspended_ns: SharedMonotonicNanos,
    resumed_ns: SharedMonotonicNanos,
}

impl WireNestedParentJoin {
    pub fn from_local(suspended: Instant, resumed: Instant) -> Option<Self> {
        let (now, shared) = bounded_clock_pair(Instant::now, shared_monotonic_now)?;
        if !(suspended < resumed && resumed <= now) {
            return None;
        }
        let translate = |at| {
            shared.checked_sub(u64::try_from(now.checked_duration_since(at)?.as_nanos()).ok()?)
        };
        let (suspended_ns, resumed_ns) = (translate(suspended)?, translate(resumed)?);
        Some(Self { suspended_ns, resumed_ns })
    }

    pub fn to_local(&self) -> Option<(Instant, Instant)> {
        let (now, shared) = bounded_clock_pair(Instant::now, shared_monotonic_now)?;
        if !(self.suspended_ns < self.resumed_ns && self.resumed_ns <= shared) {
            return None;
        }
        Some((
            now.checked_sub(Duration::from_nanos(shared - self.suspended_ns))?,
            now.checked_sub(Duration::from_nanos(shared - self.resumed_ns))?,
        ))
    }
}

fn bounded_clock_pair(
    mut local_now: impl FnMut() -> Instant,
    mut shared_now: impl FnMut() -> Option<SharedMonotonicNanos>,
) -> Option<(Instant, SharedMonotonicNanos)> {
    // Bound sampling skew rather than translating scheduler pauses into drift.
    // After bounded retries, explicitly use the non-preserving fallback.
    for _ in 0..8 {
        let before = local_now();
        let shared = shared_now()?;
        let after = local_now();
        let skew = after.saturating_duration_since(before);
        if skew <= Duration::from_millis(1) {
            return Some((before + skew / 2, shared));
        }
    }
    None
}
