use crate::error::ApiError;
use crate::response_event_channel::ResponseEventReceiver;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::config_types::Verbosity as VerbosityConfig;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::protocol::ModelVerification;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnModerationMetadataEvent;
use codex_protocol::protocol::W3cTraceContext;
use futures::Stream;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

pub const WS_REQUEST_HEADER_TRACEPARENT_CLIENT_METADATA_KEY: &str = "ws_request_header_traceparent";
pub const WS_REQUEST_HEADER_TRACESTATE_CLIENT_METADATA_KEY: &str = "ws_request_header_tracestate";

#[derive(Debug)]
pub enum ResponseEvent {
    Created,
    SafetyBuffering(SafetyBuffering),
    OutputItemDone(ResponseItem),
    OutputItemAdded(ResponseItem),
    /// Emitted when the server includes `OpenAI-Model` on the stream response.
    /// This can differ from the requested model when backend safety routing applies.
    ServerModel(String),
    /// Emitted when the server recommends additional account verification.
    ModelVerifications(Vec<ModelVerification>),
    /// Emitted when the server includes moderation metadata for first-party turn presentation.
    TurnModerationMetadata(TurnModerationMetadataEvent),
    /// Emitted when `X-Reasoning-Included: true` is present on the response,
    /// meaning the server already accounted for past reasoning tokens and the
    /// client should not re-estimate them.
    ServerReasoningIncluded(bool),
    Completed {
        response_id: String,
        token_usage: Option<TokenUsage>,
        /// Did the model affirmatively end its turn? Some providers do not set this,
        /// so we rely on fallback logic when this is `None`.
        end_turn: Option<bool>,
    },
    OutputTextDelta(String),
    ToolCallInputDelta {
        item_id: String,
        call_id: Option<String>,
        delta: String,
    },
    ReasoningSummaryDelta {
        delta: String,
        summary_index: i64,
    },
    ReasoningSummaryDone {
        item_id: String,
        text: String,
        summary_index: i64,
    },
    ReasoningContentDelta {
        delta: String,
        content_index: i64,
    },
    ReasoningSummaryPartAdded {
        summary_index: i64,
    },
    RateLimits(RateLimitSnapshot),
    ModelsEtag(String),
}

impl ResponseEvent {
    /// Reports provider output progress, excluding response headers and sideband events.
    pub fn advances_model_response(&self) -> bool {
        match self {
            Self::OutputTextDelta(delta)
            | Self::ToolCallInputDelta { delta, .. }
            | Self::ReasoningSummaryDelta { delta, .. }
            | Self::ReasoningContentDelta { delta, .. } => !delta.is_empty(),
            Self::OutputItemAdded(_)
            | Self::OutputItemDone(_)
            | Self::ReasoningSummaryDone { .. }
            | Self::Completed { .. } => true,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SafetyBuffering {
    pub use_cases: Vec<String>,
    pub reasons: Vec<String>,
    #[serde(skip)]
    pub show_buffering_ui: bool,
    #[serde(rename = "retry_model")]
    pub faster_model: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SafetyBufferingTreatment {
    pub faster_model: Option<String>,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningContext {
    Auto,
    CurrentTurn,
    AllTurns,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Reasoning {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<ReasoningEffortConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<ReasoningSummaryConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<ReasoningContext>,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TextFormatType {
    #[default]
    JsonSchema,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
pub struct TextFormat {
    /// Format type used by the OpenAI text controls.
    pub r#type: TextFormatType,
    /// When true, the server is expected to strictly validate responses.
    pub strict: bool,
    /// JSON schema for the desired output.
    pub schema: Arc<Value>,
    /// Friendly name for the format, used in telemetry/debugging.
    pub name: String,
}

/// Controls the `text` field for the Responses API, combining verbosity and
/// optional JSON schema output formatting.
#[derive(Debug, Serialize, Default, Clone, PartialEq)]
pub struct TextControls {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<OpenAiVerbosity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<TextFormat>,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum OpenAiVerbosity {
    Low,
    #[default]
    Medium,
    High,
}

impl From<VerbosityConfig> for OpenAiVerbosity {
    fn from(v: VerbosityConfig) -> Self {
        match v {
            VerbosityConfig::Low => OpenAiVerbosity::Low,
            VerbosityConfig::Medium => OpenAiVerbosity::Medium,
            VerbosityConfig::High => OpenAiVerbosity::High,
        }
    }
}

/// Request input can prepend the Responses Lite envelope without copying its
/// shared history. Contiguous access remains available for legacy consumers,
/// but serialization and ordinary iteration never materialize that copy.
///
/// Iteration, indexing, serialization and contiguous access use the sent
/// order. A builder can send selected history items inside the envelope
/// (`with_hoisted_history`); `history()` and its indices are unchanged.
#[derive(Debug, Clone, Default)]
pub struct ResponsesInput {
    prefix: Arc<[ResponseItem]>,
    shared: Arc<[ResponseItem]>,
    history_overrides: Arc<BTreeMap<usize, Arc<ResponseItem>>>,
    materialized_history: Arc<std::sync::OnceLock<Arc<[ResponseItem]>>>,
    /// Ascending history indices sent at `hoist_at` within the envelope.
    hoisted: Arc<[usize]>,
    hoist_at: usize,
    contiguous: Arc<std::sync::OnceLock<Arc<[ResponseItem]>>>,
}

impl ResponsesInput {
    pub fn with_prefix(prefix: Vec<ResponseItem>, shared: Arc<[ResponseItem]>) -> Self {
        Self::with_shared_prefix(prefix.into(), shared)
    }

    /// Bind an immutable request envelope to the history for this dispatch.
    pub fn with_shared_prefix(prefix: Arc<[ResponseItem]>, shared: Arc<[ResponseItem]>) -> Self {
        Self {
            prefix,
            shared,
            history_overrides: Arc::default(),
            materialized_history: Arc::default(),
            hoisted: Arc::from([]),
            hoist_at: 0,
            contiguous: Arc::default(),
        }
    }

    /// Attach sparse wire-only history replacements without copying the history.
    /// They retain source indices and cannot add or remove items.
    pub fn with_history_overrides(
        mut self,
        overrides: Arc<BTreeMap<usize, Arc<ResponseItem>>>,
    ) -> Self {
        self.history_overrides = overrides;
        self.materialized_history = Arc::default();
        self.contiguous = Arc::default();
        self
    }

    /// Replace the envelope while retaining the selected history and its overrides.
    pub fn with_shared_envelope(mut self, prefix: Arc<[ResponseItem]>) -> Self {
        self.prefix = prefix;
        self.clear_hoist();
        self.contiguous = Arc::default();
        self
    }

    fn history_item(&self, index: usize) -> &ResponseItem {
        self.history_overrides.get(&index).map_or_else(
            || &self.shared[index],
            Arc::as_ref,
        )
    }

    pub fn history_iter(&self) -> impl DoubleEndedIterator<Item = &ResponseItem> {
        self.shared.iter().enumerate().map(|(index, item)| {
            self.history_overrides.get(&index).map_or(item, Arc::as_ref)
        })
    }

    /// Send the history items at `indices` (strictly ascending) before the
    /// envelope item at `at`, keeping their relative order. Invalid positions
    /// leave the input unchanged.
    pub fn with_hoisted_history(mut self, at: usize, indices: Vec<usize>) -> Self {
        let valid = at <= self.prefix.len()
            && indices.windows(2).all(|pair| pair[0] < pair[1])
            && indices.last().is_some_and(|&last| last < self.shared.len());
        if valid {
            self.hoisted = indices.into();
            self.hoist_at = at;
            self.contiguous = Arc::default();
        }
        self
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &ResponseItem> {
        let (envelope_head, envelope_tail) = self.prefix.split_at(self.hoist_at);
        // Hoisted indices are few and ascending; history after the last one
        // is sent unchanged.
        let tail_start = self.hoisted.last().map_or(0, |&last| last + 1);
        envelope_head
            .iter()
            .chain(self.hoisted.iter().map(move |&index| self.history_item(index)))
            .chain(envelope_tail.iter())
            .chain(
                (0..tail_start)
                    .filter(move |index| self.hoisted.binary_search(index).is_err())
                    .map(|index| self.history_item(index)),
            )
            .chain((tail_start..self.shared.len()).map(|index| self.history_item(index)))
    }

    /// Sent position of history item `index`.
    pub fn history_wire_index(&self, index: usize) -> usize {
        match self.hoisted.binary_search(&index) {
            Ok(rank) => self.hoist_at + rank,
            Err(before) => self.prefix.len() + self.hoisted.len() + index - before,
        }
    }

    /// Sent position of envelope item `index`.
    pub fn prepended_wire_index(&self, index: usize) -> usize {
        if index < self.hoist_at {
            index
        } else {
            index + self.hoisted.len()
        }
    }

    /// For a reordered dispatch, each sent item's position in the logical
    /// `prepended_items()` then `history()` sequence. `None` when the sent
    /// order is that sequence.
    pub fn logical_positions(&self) -> Option<Vec<usize>> {
        if self.hoisted.is_empty() {
            return None;
        }
        let envelope = self.prefix.len();
        let mut positions = Vec::with_capacity(self.len());
        positions.extend(0..self.hoist_at);
        positions.extend(self.hoisted.iter().map(|&index| envelope + index));
        positions.extend(self.hoist_at..envelope);
        positions.extend(
            (0..self.shared.len())
                .filter(|index| self.hoisted.binary_search(index).is_err())
                .map(|index| envelope + index),
        );
        Some(positions)
    }

    pub fn len(&self) -> usize {
        self.prefix.len() + self.shared.len()
    }
    pub fn is_empty(&self) -> bool {
        self.prefix.is_empty() && self.shared.is_empty()
    }
    pub fn first(&self) -> Option<&ResponseItem> {
        self.iter().next()
    }

    /// Only the request-builder envelope; never includes conversation history.
    pub fn prepended_items(&self) -> &[ResponseItem] {
        &self.prefix
    }

    /// The selected provider history, excluding request-builder prefix items.
    pub fn history(&self) -> &Arc<[ResponseItem]> {
        if self.history_overrides.is_empty() {
            return &self.shared;
        }
        self.materialized_history
            .get_or_init(|| self.history_iter().cloned().collect::<Vec<_>>().into())
    }

    /// Apply a one-to-one wire normalization without materializing history.
    pub fn rewrite_items(&mut self, mut rewrite: impl FnMut(&ResponseItem) -> Option<ResponseItem>) {
        let mut changed = false;
        for index in 0..self.prefix.len() {
            if let Some(replacement) = rewrite(&self.prefix[index]) {
                Arc::make_mut(&mut self.prefix)[index] = replacement;
                changed = true;
            }
        }
        let mut history_changed = false;
        for index in 0..self.shared.len() {
            if let Some(replacement) = rewrite(self.history_item(index)) {
                Arc::make_mut(&mut self.history_overrides).insert(index, Arc::new(replacement));
                history_changed = true;
            }
        }
        if history_changed {
            self.materialized_history = Arc::default();
        }
        if changed || history_changed {
            self.contiguous = Arc::default();
        }
    }

    /// Indexed inspection (sent order) must not materialize the contiguous
    /// compatibility copy.
    pub fn get_item(&self, index: usize) -> Option<&ResponseItem> {
        let hoisted = self.hoisted.len();
        if index < self.hoist_at {
            self.prefix.get(index)
        } else if index < self.hoist_at + hoisted {
            Some(self.history_item(self.hoisted[index - self.hoist_at]))
        } else if index < self.prefix.len() + hoisted {
            self.prefix.get(index - hoisted)
        } else {
            // The rank-th history item that was not hoisted.
            let mut history_index = index - self.prefix.len() - hoisted;
            for &hoisted_index in self.hoisted.iter() {
                if hoisted_index > history_index {
                    break;
                }
                history_index += 1;
            }
            (history_index < self.shared.len()).then(|| self.history_item(history_index))
        }
    }

    pub fn update_segments(&mut self, mut update: impl FnMut(&mut Arc<[ResponseItem]>)) {
        if !self.history_overrides.is_empty() {
            self.shared = Arc::clone(self.history());
            self.history_overrides = Arc::default();
            self.materialized_history = Arc::default();
        }
        let lengths = (self.prefix.len(), self.shared.len());
        update(&mut self.prefix);
        update(&mut self.shared);
        if (self.prefix.len(), self.shared.len()) != lengths {
            self.clear_hoist();
        }
        // Other immutable request clones can retain their shared materialization.
        self.contiguous = Arc::default();
    }

    fn clear_hoist(&mut self) {
        self.hoisted = Arc::from([]);
        self.hoist_at = 0;
    }
}

impl From<Arc<[ResponseItem]>> for ResponsesInput {
    fn from(shared: Arc<[ResponseItem]>) -> Self {
        Self::with_prefix(Vec::new(), shared)
    }
}

impl From<Vec<ResponseItem>> for ResponsesInput {
    fn from(items: Vec<ResponseItem>) -> Self {
        Self::from(Arc::<[ResponseItem]>::from(items))
    }
}

impl std::ops::Deref for ResponsesInput {
    type Target = Arc<[ResponseItem]>;
    fn deref(&self) -> &Self::Target {
        if self.prefix.is_empty() && self.hoisted.is_empty() {
            return self.history();
        }
        self.contiguous
            .get_or_init(|| self.iter().cloned().collect::<Vec<_>>().into())
    }
}

impl std::ops::DerefMut for ResponsesInput {
    fn deref_mut(&mut self) -> &mut Self::Target {
        if !self.prefix.is_empty() || !self.hoisted.is_empty() {
            self.shared = Arc::clone(std::ops::Deref::deref(self));
            self.prefix = Arc::from([]);
            self.clear_hoist();
        } else if !self.history_overrides.is_empty() {
            self.shared = Arc::clone(self.history());
        }
        self.history_overrides = Arc::default();
        self.materialized_history = Arc::default();
        self.contiguous = Arc::default();
        &mut self.shared
    }
}

impl PartialEq for ResponsesInput {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl Serialize for ResponsesInput {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut sequence = serializer.serialize_seq(Some(self.len()))?;
        for item in self.iter() {
            sequence.serialize_element(item)?;
        }
        sequence.end()
    }
}


/// Diagnostic comparison only; does not change cache routing or conversation state.
#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct PromptCacheOptions {
    pub comparison_response_id: String,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct ResponsesApiRequest {
    pub model: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub instructions: Arc<str>,
    pub input: ResponsesInput,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Arc<[Value]>>,
    pub tool_choice: String,
    pub parallel_tool_calls: bool,
    pub reasoning: Option<Reasoning>,
    pub store: bool,
    pub stream: bool,
    pub include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_options: Option<PromptCacheOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<TextControls>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_ordered_client_metadata"
    )]
    pub client_metadata: Option<HashMap<String, String>>,
}

// Each request can rebuild this map with a different hash seed. Keep key order
// stable on both transports without freezing per-request metadata values.
fn serialize_ordered_client_metadata<S: serde::Serializer>(
    metadata: &Option<HashMap<String, String>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let Some(metadata) = metadata else {
        return serializer.serialize_none();
    };
    let mut fields: Vec<_> = metadata.iter().collect();
    fields.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    serializer.collect_map(fields)
}

impl From<&ResponsesApiRequest> for ResponseCreateWsRequest {
    fn from(request: &ResponsesApiRequest) -> Self {
        Self {
            model: request.model.clone(),
            instructions: Arc::clone(&request.instructions),
            previous_response_id: None,
            input: request.input.clone(),
            tools: request.tools.clone(),
            tool_choice: request.tool_choice.clone(),
            parallel_tool_calls: request.parallel_tool_calls,
            reasoning: request.reasoning.clone(),
            store: request.store,
            stream: Some(request.stream),
            include: request.include.clone(),
            service_tier: request.service_tier.clone(),
            prompt_cache_key: request.prompt_cache_key.clone(),
            prompt_cache_options: request.prompt_cache_options.clone(),
            text: request.text.clone(),
            generate: None,
            client_metadata: request.client_metadata.clone(),
        }
    }
}

#[derive(Debug, Serialize, Clone)]
pub struct ResponseCreateWsRequest {
    pub model: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub instructions: Arc<str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    pub input: ResponsesInput,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Arc<[Value]>>,
    pub tool_choice: String,
    pub parallel_tool_calls: bool,
    pub reasoning: Option<Reasoning>,
    pub store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    pub include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_options: Option<PromptCacheOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<TextControls>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generate: Option<bool>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_ordered_client_metadata"
    )]
    pub client_metadata: Option<HashMap<String, String>>,
}

pub fn response_create_client_metadata(
    client_metadata: Option<HashMap<String, String>>,
    trace: Option<&W3cTraceContext>,
) -> Option<HashMap<String, String>> {
    let mut client_metadata = client_metadata.unwrap_or_default();

    if let Some(traceparent) = trace.and_then(|trace| trace.traceparent.as_deref()) {
        client_metadata.insert(
            WS_REQUEST_HEADER_TRACEPARENT_CLIENT_METADATA_KEY.to_string(),
            traceparent.to_string(),
        );
    }
    if let Some(tracestate) = trace.and_then(|trace| trace.tracestate.as_deref()) {
        client_metadata.insert(
            WS_REQUEST_HEADER_TRACESTATE_CLIENT_METADATA_KEY.to_string(),
            tracestate.to_string(),
        );
    }

    (!client_metadata.is_empty()).then_some(client_metadata)
}

#[derive(Debug, Serialize, Clone)]
#[serde(tag = "type")]
#[allow(clippy::large_enum_variant)]
pub enum ResponsesWsRequest {
    #[serde(rename = "response.create")]
    ResponseCreate(ResponseCreateWsRequest),
}

// Canonicalize schema syntax, not arbitrary JSON. In particular the order
// inside "properties" controls Structured Outputs field order.
fn canonicalize_output_schema(schema: &mut Value) {
    let Some(fields) = schema.as_object_mut() else {
        return;
    };
    fields.sort_keys();
    for (keyword, value) in fields {
        match keyword.as_str() {
            "required" => sort_schema_string_set(value, /* schema_types */ false),
            "type" => sort_schema_string_set(value, /* schema_types */ true),
            "properties" | "patternProperties" | "dependentSchemas" | "$defs" | "definitions" => {
                if let Some(children) = value.as_object_mut() {
                    if matches!(keyword.as_str(), "$defs" | "definitions") {
                        children.sort_keys();
                    }
                    for child in children.values_mut() {
                        canonicalize_output_schema(child);
                    }
                }
            }
            "dependentRequired" | "dependencies" => {
                if let Some(entries) = value.as_object_mut() {
                    entries.sort_keys();
                    for dependency in entries.values_mut() {
                        if dependency.is_array() {
                            sort_schema_string_set(dependency, /* schema_types */ false);
                        } else if keyword == "dependencies" {
                            canonicalize_output_schema(dependency);
                        }
                    }
                }
            }
            "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                if let Some(children) = value.as_array_mut() {
                    for child in children {
                        canonicalize_output_schema(child);
                    }
                }
            }
            "items" if value.is_array() => {
                if let Some(children) = value.as_array_mut() {
                    for child in children {
                        canonicalize_output_schema(child);
                    }
                }
            }
            "items" | "additionalItems" | "additionalProperties" | "contains" | "if" | "then"
            | "else" | "not" | "propertyNames" | "unevaluatedItems" | "unevaluatedProperties" => {
                canonicalize_output_schema(value);
            }
            _ => {}
        }
    }
}

fn sort_schema_string_set(value: &mut Value, schema_types: bool) {
    let Some(values) = value.as_array_mut() else {
        return;
    };
    let mut seen = std::collections::HashSet::with_capacity(values.len());
    // Do not repair malformed arrays or reinterpret literal/default data.
    if values.iter().all(|value| {
        value.as_str().is_some_and(|name| {
            (!schema_types
                || matches!(
                    name,
                    "array" | "boolean" | "integer" | "null" | "number" | "object" | "string"
                ))
                && seen.insert(name)
        })
    }) {
        values.sort_unstable_by(|left, right| left.as_str().cmp(&right.as_str()));
    }
}

pub fn create_text_param_for_request(
    verbosity: Option<VerbosityConfig>,
    output_schema: &Option<Value>,
    output_schema_strict: bool,
) -> Option<TextControls> {
    if verbosity.is_none() && output_schema.is_none() {
        return None;
    }

    Some(TextControls {
        verbosity: verbosity.map(std::convert::Into::into),
        format: output_schema.as_ref().map(|schema| {
            let mut schema = schema.clone();
            canonicalize_output_schema(&mut schema);
            TextFormat {
                r#type: TextFormatType::JsonSchema,
                strict: output_schema_strict,
                schema: Arc::new(schema),
                name: "codex_output_schema".to_string(),
            }
        }),
    })
}

pub struct ResponseStream {
    pub rx_event: ResponseEventReceiver<ApiError>,
    /// Server-assigned `x-request-id` response header, when present.
    pub upstream_request_id: Option<String>,
}

impl Stream for ResponseStream {
    type Item = Result<ResponseEvent, ApiError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx_event.poll_recv(cx)
    }
}
