use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_utils_string::approx_tokens_from_byte_count;
use serde::Deserialize;
use serde::Serialize;
use serde::ser::SerializeMap;
use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::BinaryHeap;
use std::sync::Arc;
use std::sync::OnceLock;

use crate::ToolPayload;

const TELEMETRY_PREVIEW_MAX_BYTES: usize = 2 * 1024;
const TELEMETRY_PREVIEW_MAX_LINES: usize = 64;
const TELEMETRY_PREVIEW_TRUNCATION_NOTICE: &str = "[... telemetry preview truncated ...]";

/// A zero-based, end-exclusive range in the canonical artifact byte stream.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CanonicalByteRange {
    pub start: u64,
    pub end: u64,
}

impl CanonicalByteRange {
    pub fn new(start: u64, end: u64) -> Self {
        Self { start, end }
    }

    pub fn len(self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(self) -> bool {
        self.start == self.end
    }
}

/// Offset entry produced while canonical JSON is serialized. Ranges cover the
/// lexical JSON value itself (including string quotes and escapes).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CanonicalJsonPointer {
    pub range: CanonicalByteRange,
    pub exact_bytes: u64,
    pub direct_children: Vec<String>,
    /// Largest byte-selector payload proven to fit the recovery response
    /// ceiling. Filled by the artifact owner because it owns that envelope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_chunk_bytes: Option<u64>,
}

/// In-memory addresses share their ancestor paths. The wire representation
/// remains the original flat pointer map for existing readers and receipts.
#[derive(Clone, Debug, Default)]
pub struct CanonicalJsonIndex {
    root: Option<Arc<JsonIndexNode>>,
    legacy: Option<Arc<BTreeMap<String, CanonicalJsonPointer>>>,
}

#[derive(Clone, Debug, PartialEq)]
struct JsonIndexNode {
    range: CanonicalByteRange,
    children: JsonIndexChildren,
}

#[derive(Clone, Debug, Default, PartialEq)]
enum JsonIndexChildren {
    #[default]
    None,
    Array(Vec<JsonIndexNode>),
    Object(Vec<(String, JsonIndexNode)>),
}

impl CanonicalJsonIndex {
    pub fn is_empty(&self) -> bool {
        self.root.is_none() && self.legacy.as_deref().is_none_or(BTreeMap::is_empty)
    }

    pub fn range(&self, pointer: &str) -> Option<CanonicalByteRange> {
        self.extent(pointer).map(|(range, _)| range)
    }

    pub fn extent(&self, pointer: &str) -> Option<(CanonicalByteRange, u64)> {
        if let Some(legacy) = &self.legacy {
            return legacy.get(pointer).map(|entry| (entry.range, entry.exact_bytes));
        }
        let range = self.node(pointer)?.range;
        Some((range, range.len()))
    }

    fn node(&self, pointer: &str) -> Option<&JsonIndexNode> {
        let mut node = self.root.as_deref()?;
        if !pointer.is_empty() {
            for part in pointer.strip_prefix('/')?.split('/') {
                node = match &node.children {
                    JsonIndexChildren::None => return None,
                    JsonIndexChildren::Array(nodes) => {
                        if (part.len() > 1 && part.starts_with('0'))
                            || !part.bytes().all(|byte| byte.is_ascii_digit())
                        {
                            return None;
                        }
                        nodes.get(part.parse::<usize>().ok()?)?
                    }
                    JsonIndexChildren::Object(nodes) => {
                        let key = decode_pointer_segment(part)?;
                        &nodes[nodes.binary_search_by(|(candidate, _)| candidate.as_str().cmp(&key)).ok()?].1
                    }
                };
            }
        }
        Some(node)
    }

    pub fn all_ranges_within(&self, bytes: u64) -> bool {
        self.root.as_ref().is_none_or(|node| node.ranges_within(bytes))
            && self.legacy.as_ref().is_none_or(|entries| entries.values().all(|entry| {
                entry.range.start <= entry.range.end && entry.range.end <= bytes
            }))
    }

    pub fn matches_address(&self, pointer: &str, entry: &CanonicalJsonPointer) -> bool {
        if let Some(legacy) = &self.legacy {
            return legacy.get(pointer) == Some(entry);
        }
        self.node(pointer).is_some_and(|node| {
            if entry.range != node.range || entry.exact_bytes != node.range.len()
                || entry.recovery_chunk_bytes.is_some()
            {
                return false;
            }
            let children = node.children(usize::MAX);
            children.len() == entry.direct_children.len() &&
                children.iter().zip(&entry.direct_children).all(|((suffix, _), recorded)| {
                    recorded.strip_prefix(pointer) == Some(suffix.as_str())
                })
        })
    }

    pub fn matches_wire_map(&self, map: &BTreeMap<String, CanonicalJsonPointer>) -> bool {
        if let Some(legacy) = &self.legacy {
            return legacy.as_ref() == map;
        }
        self.root.as_ref().map_or(0, |node| node.entry_count()) == map.len()
            && map.iter().all(|(pointer, entry)| self.matches_address(pointer, entry))
    }

    pub fn root_children(&self, limit: usize) -> Vec<(String, CanonicalByteRange)> {
        if let Some(root) = &self.root {
            return root.children(limit);
        }
        let Some(legacy) = &self.legacy else { return Vec::new() };
        legacy.get("").into_iter().flat_map(|entry| &entry.direct_children).take(limit)
            .filter_map(|pointer| Some((pointer.clone(), legacy.get(pointer)?.range)))
            .collect()
    }

    pub fn from_wire_map(map: BTreeMap<String, CanonicalJsonPointer>) -> Self {
        Self { root: None, legacy: Some(Arc::new(map)) }
    }

    pub fn wire_entries(&self) -> Option<&BTreeMap<String, CanonicalJsonPointer>> {
        self.legacy.as_deref()
    }

    /// Read a single legacy-compatible address without flattening the index.
    pub fn address(&self, pointer: &str) -> Option<Cow<'_, CanonicalJsonPointer>> {
        if let Some(legacy) = &self.legacy {
            return legacy.get(pointer).map(Cow::Borrowed);
        }
        let node = self.node(pointer)?;
        let direct_children = node.children(usize::MAX).into_iter()
            .map(|(suffix, _)| format!("{pointer}{suffix}")).collect();
        Some(Cow::Owned(node.wire_address(direct_children)))
    }

    pub fn entry_count(&self) -> usize {
        self.legacy.as_ref().map_or_else(
            || self.root.as_ref().map_or(0, |node| node.entry_count()),
            |entries| entries.len(),
        )
    }
}

fn decode_pointer_segment(part: &str) -> Option<std::borrow::Cow<'_, str>> {
    if !part.contains('~') {
        return Some(std::borrow::Cow::Borrowed(part));
    }
    let mut decoded = String::with_capacity(part.len());
    let mut segments = part.split('~');
    decoded.push_str(segments.next()?);
    for escaped in segments {
        let (byte, rest) = escaped.split_at_checked(1)?;
        decoded.push(match byte {
            "0" => '~',
            "1" => '/',
            _ => return None,
        });
        decoded.push_str(rest);
    }
    Some(std::borrow::Cow::Owned(decoded))
}

impl JsonIndexNode {
    fn ranges_within(&self, bytes: u64) -> bool {
        self.range.start <= self.range.end && self.range.end <= bytes && match &self.children {
            JsonIndexChildren::None => true,
            JsonIndexChildren::Array(nodes) => nodes.iter().all(|node| node.ranges_within(bytes)),
            JsonIndexChildren::Object(nodes) => nodes.iter().all(|(_, node)| node.ranges_within(bytes)),
        }
    }

    fn entry_count(&self) -> usize {
        1 + match &self.children {
            JsonIndexChildren::None => 0,
            JsonIndexChildren::Array(nodes) => nodes.iter().map(JsonIndexNode::entry_count).sum::<usize>(),
            JsonIndexChildren::Object(nodes) => nodes.iter().map(|(_, node)| node.entry_count()).sum::<usize>(),
        }
    }

    fn children(&self, limit: usize) -> Vec<(String, CanonicalByteRange)> {
        match &self.children {
            JsonIndexChildren::None => Vec::new(),
            JsonIndexChildren::Array(nodes) => nodes.iter().take(limit).enumerate()
                .map(|(index, node)| (format!("/{index}"), node.range)).collect(),
            JsonIndexChildren::Object(nodes) => nodes.iter().take(limit)
                .map(|(key, node)| (format!("/{}", codex_utils_string::json_pointer_segment(key)), node.range))
                .collect(),
        }
    }

    fn wire_address(&self, direct_children: Vec<String>) -> CanonicalJsonPointer {
        CanonicalJsonPointer {
            range: self.range,
            exact_bytes: self.range.len(),
            direct_children,
            recovery_chunk_bytes: None,
        }
    }
}

impl PartialEq for CanonicalJsonIndex {
    fn eq(&self, other: &Self) -> bool {
        match (&self.legacy, &other.legacy) {
            (None, None) => self.root == other.root,
            (Some(left), Some(right)) => left == right,
            (None, Some(right)) => self.matches_wire_map(right),
            (Some(left), None) => other.matches_wire_map(left),
        }
    }
}

struct WirePointer<'a> {
    path: String,
    node: &'a JsonIndexNode,
}

impl PartialEq for WirePointer<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
    }
}

impl Eq for WirePointer<'_> {}

impl PartialOrd for WirePointer<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WirePointer<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        other.path.cmp(&self.path)
    }
}

impl Serialize for CanonicalJsonIndex {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(legacy) = &self.legacy {
            return legacy.as_ref().serialize(serializer);
        }
        let mut map = serializer.serialize_map(Some(self.entry_count()))?;
        let mut frontier = BinaryHeap::new();
        if let Some(root) = self.root.as_deref() {
            frontier.push(WirePointer { path: String::new(), node: root });
        }
        // Keep the BTreeMap wire order, including when a sibling sorts before
        // an earlier entry's descendants, without storing every expanded path.
        while let Some(WirePointer { path, node }) = frontier.pop() {
            let mut children = Vec::new();
            let mut queue_child = |suffix: &dyn std::fmt::Display, child| {
                let child_path = format!("{path}/{suffix}");
                children.push(child_path.clone());
                frontier.push(WirePointer { path: child_path, node: child });
            };
            match &node.children {
                JsonIndexChildren::None => {}
                JsonIndexChildren::Array(nodes) => {
                    for (position, child) in nodes.iter().enumerate() {
                        queue_child(&position, child);
                    }
                }
                JsonIndexChildren::Object(nodes) => {
                    for (key, child) in nodes {
                        queue_child(&codex_utils_string::json_pointer_segment(key), child);
                    }
                }
            }
            map.serialize_entry(&path, &node.wire_address(children))?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for CanonicalJsonIndex {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::from_wire_map(BTreeMap::deserialize(deserializer)?))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonicalToolResultKind {
    Text,
    Bytes,
    Json,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolProjectionInclusion {
    Included,
    Omitted,
    Directory,
}

/// A stable semantic address into a canonical result. Atomic sections own one
/// contiguous byte range; directory sections own children and no range.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolProjectionSection {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<JsonValue>,
    pub exact_bytes: u64,
    pub inclusion: ToolProjectionInclusion,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_range: Option<CanonicalByteRange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_chunk_bytes: Option<u64>,
}

/// Exact payload and identity from which every model projection and recovery
/// selector is derived.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CanonicalToolResult {
    pub kind: CanonicalToolResultKind,
    #[serde(skip)]
    pub bytes: Vec<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<JsonValue>,
    pub sha256: String,
    pub exact_bytes: u64,
    pub approximate_tokens: u64,
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable_ranges: Vec<CanonicalByteRange>,
    #[serde(default, skip_serializing_if = "CanonicalJsonIndex::is_empty")]
    pub json_pointers: CanonicalJsonIndex,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<ToolProjectionSection>,
}

impl CanonicalToolResult {
    pub fn text(text: impl Into<String>) -> Self {
        let text = text.into();
        Self::from_bytes(
            CanonicalToolResultKind::Text,
            text.into_bytes(),
            None,
            CanonicalJsonIndex::default(),
        )
    }

    pub fn bytes(bytes: Vec<u8>) -> Self {
        Self::from_bytes(CanonicalToolResultKind::Bytes, bytes, None, CanonicalJsonIndex::default())
    }

    pub fn json(value: JsonValue) -> Self {
        let mut canonical = Self::json_bytes(&value);
        canonical.value = Some(value);
        canonical
    }

    /// Canonical JSON and selector index for storage, without owning a second
    /// parsed value. Consumers of the parsed value should use `json`.
    pub fn json_bytes(value: &JsonValue) -> Self {
        let mut bytes = Vec::new();
        let pointers = CanonicalJsonIndex {
            root: Some(Arc::new(serialize_canonical_json(value, &mut bytes))),
            legacy: None,
        };
        Self::from_bytes(CanonicalToolResultKind::Json, bytes, None, pointers)
    }

    fn from_bytes(
        kind: CanonicalToolResultKind,
        bytes: Vec<u8>,
        value: Option<JsonValue>,
        json_pointers: CanonicalJsonIndex,
    ) -> Self {
        let exact_bytes = bytes.len() as u64;
        Self {
            kind,
            sha256: hex::encode(Sha256::digest(&bytes)),
            approximate_tokens: approx_tokens_from_byte_count(bytes.len()),
            exact_bytes,
            bytes,
            value,
            complete: true,
            unavailable_ranges: Vec::new(),
            json_pointers,
            sections: Vec::new(),
        }
    }
}

/// The single model-facing projection envelope. `result` remains native JSON
/// internally and is serialized only by the direct Responses API boundary.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolProjectionV1 {
    pub version: u8,
    pub tool: String,
    pub outcome: String,
    pub canonical_sha256: String,
    pub canonical_bytes: u64,
    pub canonical_approximate_tokens: u64,
    pub canonical_complete: bool,
    pub model_bytes: u64,
    pub model_approximate_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<ToolProjectionSection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_sections: Vec<String>,
    pub result: JsonValue,
}

fn serialize_canonical_json(value: &JsonValue, output: &mut Vec<u8>) -> JsonIndexNode {
    let start = output.len() as u64;
    let children = match value {
        JsonValue::Null => {
            output.extend_from_slice(b"null");
            JsonIndexChildren::None
        }
        JsonValue::Bool(value) => {
            output.extend_from_slice(if *value { b"true" } else { b"false" });
            JsonIndexChildren::None
        }
        JsonValue::Number(value) => {
            output.extend_from_slice(value.to_string().as_bytes());
            JsonIndexChildren::None
        }
        JsonValue::String(value) => {
            append_json_string(value, output);
            JsonIndexChildren::None
        }
        JsonValue::Array(values) => {
            output.push(b'[');
            let nodes = values.iter().enumerate().map(|(index, value)| {
                if index != 0 {
                    output.push(b',');
                }
                serialize_canonical_json(value, output)
            }).collect();
            output.push(b']');
            JsonIndexChildren::Array(nodes)
        }
        JsonValue::Object(values) => {
            output.push(b'{');
            let mut entries = values.iter().collect::<Vec<_>>();
            entries.sort_unstable_by_key(|(key, _)| *key);
            let nodes = entries.into_iter().enumerate().map(|(index, (key, value))| {
                if index != 0 {
                    output.push(b',');
                }
                append_json_string(key, output);
                output.push(b':');
                (key.clone(), serialize_canonical_json(value, output))
            }).collect();
            output.push(b'}');
            JsonIndexChildren::Object(nodes)
        }
    };
    JsonIndexNode { range: CanonicalByteRange::new(start, output.len() as u64), children }
}

fn append_json_string(value: &str, output: &mut Vec<u8>) {
    let start = output.len();
    if serde_json::to_writer(&mut *output, value).is_err() {
        // `str` serialization is infallible for serde_json today. Preserve a
        // valid canonical JSON stream if that contract ever changes.
        output.truncate(start);
        output.extend_from_slice(b"null");
    }
}

/// Typed result state used by model-output projection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolOutputOutcome {
    Success,
    Failure,
    TimedOut,
    /// Execution is still live and can be resumed by the host.
    Yielded,
    Skipped,
}

/// Why a tool result could not exercise the requested capability.
///
/// A skipped result is non-success, but only `BlockingRequiredOperation`
/// constitutes failure evidence for the sampling governor.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutputSkipDisposition {
    Deferred,
    Suppressed,
    NotApplicable,
    BlockingRequiredOperation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolOutputOutcomeContext {
    pub outcome: ToolOutputOutcome,
    pub skip_disposition: Option<ToolOutputSkipDisposition>,
}

impl ToolOutputOutcomeContext {
    pub const fn new(outcome: ToolOutputOutcome) -> Self {
        Self {
            outcome,
            skip_disposition: None,
        }
    }

    pub const fn skipped(disposition: Option<ToolOutputSkipDisposition>) -> Self {
        Self {
            outcome: ToolOutputOutcome::Skipped,
            skip_disposition: disposition,
        }
    }
}

/// Producer-supplied diagnostic classification used by model-output projection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolOutputDiagnosticClass {
    Normal,
    HighSignal,
}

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
}

pub fn code_mode_tool_search_result(
    status: CodeModeToolSearchStatus,
    tools: Vec<JsonValue>,
    omitted_result_count: Option<usize>,
) -> JsonValue {
    serde_json::json!({
        "status": status.as_str(),
        "execution": "client",
        "search_complete": matches!(status, CodeModeToolSearchStatus::Completed),
        "tools": tools,
        "omitted_result_count": omitted_result_count,
    })
}

/// Producer-owned category for a structured model-projection fragment.
///
/// Categories describe semantics only. They are not serialized into the public
/// protocol and producers remain free to omit fragments entirely.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ToolOutputProjectionFragmentKind {
    ErrorOrDiagnostic,
    ValidationFailureOrFinalSummary,
    ProcessFinalStatus,
    ContextualSpillableText,
}

/// A typed, handler-supplied fragment eligible for the bounded model projection.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ShellOutputProjectionSource {
    pub exit_code: i32,
    pub command_text: Option<String>,
    /// Exact producer streams, only when they cover the same aggregate chunk.
    pub streams: Option<(String, String)>,
}

/// A typed, handler-supplied fragment eligible for the bounded model projection.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ToolOutputProjectionFragment {
    /// Stable producer-owned identity for exact selection and recovery accounting.
    pub id: Option<String>,
    pub kind: ToolOutputProjectionFragmentKind,
    pub text: Arc<str>,
    /// Defer diagnostic selection until envelope/section overhead is known.
    /// `text` remains canonical input, not an already-budgeted summary.
    pub shell_output: Option<ShellOutputProjectionSource>,
}

impl ToolOutputProjectionFragment {
    pub fn new(kind: ToolOutputProjectionFragmentKind, text: impl Into<Arc<str>>) -> Self {
        Self {
            id: None,
            kind,
            text: text.into(),
            shell_output: None,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }
}

/// Typed inputs for reducing a textual model projection.
///
/// `spillable_text` is producer text that may be represented by an opaque
/// artifact. `essential_inline` contains control/state data that must remain
/// visible. The dispatcher must consume these fields directly and never infer
/// them by parsing a rendered response.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutputProjectionMetadata {
    pub outcome: ToolOutputOutcome,
    pub diagnostic_class: ToolOutputDiagnosticClass,
    /// Optional structured high-signal content. An empty collection preserves
    /// the generic spillable-text projection used by existing producers.
    pub fragments: Vec<ToolOutputProjectionFragment>,
    pub spillable_text: Vec<Arc<str>>,
    pub essential_inline: JsonValue,
    pub requested_limit: Option<usize>,
    /// Producer-owned exact line ranges that are safe to drain from the raw
    /// artifact without another model decision. Empty means fail open to the
    /// existing model-driven `read_tool_output` path.
    pub predetermined_ranges: Vec<ToolOutputProjectionRange>,
    /// Producer-owned exact JSON Pointer selectors that are safe to drain from
    /// the canonical JSON artifact without another model decision. Empty means
    /// fail open to the existing model-driven `read_tool_output` path.
    pub predetermined_json_pointers: Vec<ToolOutputProjectionJsonPointer>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
pub struct ToolOutputProjectionRange {
    /// Stable producer-owned range identity; never inferred from rendered text.
    pub id: String,
    /// Inclusive one-based line bounds in the canonical raw artifact.
    pub start_line: usize,
    pub end_line: usize,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
pub struct ToolOutputProjectionJsonPointer {
    /// Stable producer-owned selector identity; never inferred from rendered text.
    pub id: String,
    /// RFC 6901 pointer into the canonical JSON artifact.
    pub pointer: String,
}


/// Model-facing output contract returned by executable tool runtimes.
pub trait ToolOutput: Send {

    fn log_preview(&self) -> String;

    /// Exact UTF-8 byte and line counts for `log_preview`, when already known.
    /// Returning `None` preserves the existing preview-based logging path.
    fn log_output_stats(&self) -> Option<(usize, usize)> {
        None
    }

    fn success_for_logging(&self) -> bool;

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        if self.success_for_logging() {
            ToolOutputOutcome::Success
        } else {
            ToolOutputOutcome::Failure
        }
    }

    fn outcome_context(&self) -> ToolOutputOutcomeContext {
        ToolOutputOutcomeContext::new(self.outcome_for_logging())
    }

    /// Internal, request-local signal consumed by the normal sampling loop.
    /// This is never serialized into the public protocol.
    fn sampling_request_signal(&self) -> Option<JsonValue> {
        None
    }

    /// Owner-issued proof that deterministic continuations were completed by
    /// the host before this result was returned to the model.
    fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        Vec::new()
    }

    /// Request-local owner key used to carry deterministic nested-tool evidence
    /// to the model-facing result that owns the next sampling boundary.
    fn deterministic_continuation_owner_key(&self) -> Option<String> {
        None
    }

    /// Exact model-facing values recovered by the tool owner. The runtime only
    /// accepts these when paired with one deterministic continuation receipt.
    fn deterministic_continuation_content(&self) -> Vec<JsonValue> {
        Vec::new()
    }

    /// Returns typed projection inputs for textual output, if this output may
    /// be reduced for a direct or code-mode model consumer.
    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        None
    }

    /// Whether the dispatcher must materialize the canonical result even when
    /// the already-bounded model projection would otherwise fit inline.
    ///
    /// Producers use this when their visible response is intentionally only a
    /// projection of a larger authoritative result.
    fn requires_canonical_artifact(&self) -> bool {
        false
    }

    /// Whether generic recovery storage may retain this producer's evidence.
    /// Model-only/private outputs must opt out until typed recovery enforces
    /// their access boundary. Fitting outputs stay native; oversized delivery
    /// is explicitly unavailable rather than spilling into ordinary artifacts.
    fn allows_generic_artifact_retention(&self) -> bool {
        true
    }

    /// Host delivery status, distinct from execution success and output text.
    fn model_delivery_unavailable(&self) -> bool {
        false
    }

    /// Bounded host settlement notice that must survive an already-built model
    /// projection. This does not replace the producer's canonical result.
    fn model_delivery_notice(&self) -> Option<&str> {
        None
    }

    /// Returns the exact producer result before any model-facing rendering.
    fn canonical_result(&self, payload: &ToolPayload) -> Option<CanonicalToolResult> {
        let metadata = self.projection_metadata()?;
        if metadata.spillable_text.len() == 1 {
            Some(CanonicalToolResult::text(
                metadata
                    .spillable_text
                    .into_iter()
                    .next()
                    .map(|text| text.to_string())
                    .unwrap_or_default(),
            ))
        } else {
            Some(CanonicalToolResult::json(self.code_mode_result(payload)))
        }
    }

    /// Owner-supplied failure without rendering/cloning the full result. None
    /// means unclassified; diagnostic text must not be used to infer a cause.
    fn tool_failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        None
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem;

    /// Materializes the provider response and projection metadata together.
    ///
    /// Producers whose response and metadata share an expensive source buffer
    /// can override this to decode or classify that buffer once.
    fn to_response_item_with_projection_metadata(
        &self,
        call_id: &str,
        payload: &ToolPayload,
    ) -> (ResponseInputItem, Option<ToolOutputProjectionMetadata>) {
        (
            self.to_response_item(call_id, payload),
            self.projection_metadata(),
        )
    }

    /// Returns the tool call id exposed to `PostToolUse` hooks for this output.
    fn post_tool_use_id(&self, call_id: &str) -> String {
        call_id.to_string()
    }

    /// Returns the tool input exposed to `PostToolUse` hooks for this output.
    fn post_tool_use_input(&self, _payload: &ToolPayload) -> Option<JsonValue> {
        None
    }

    /// Returns the original local execution cwd reported as `PostToolUse` hook
    /// `cwd`, including results collected after the turn cwd changed. `None`
    /// (remote commands and tools without a per-call cwd) keeps the host cwd;
    /// this never changes where the hook process is launched.
    fn post_tool_use_cwd(&self) -> Option<codex_utils_path_uri::PathUri> {
        None
    }

    /// Returns the stable value exposed to `PostToolUse` hooks for this tool output.
    ///
    /// Tool handlers decide whether a tool participates in `PostToolUse`, but
    /// this method lets the output type own any conversion from model-facing
    /// response content to hook-facing data. Returning `None` means the output
    /// should not produce a post-use hook payload, not merely that the tool had
    /// empty output.
    fn post_tool_use_response(&self, _call_id: &str, _payload: &ToolPayload) -> Option<JsonValue> {
        None
    }

    fn code_mode_result(&self, payload: &ToolPayload) -> JsonValue {
        response_input_to_code_mode_result(self.to_response_item("", payload))
    }

    /// Display room left in the owning cell. Exact programmatic data remains
    /// independent of this budget unless the output owner explicitly projects it.
    fn code_mode_result_with_budget(&self, payload: &ToolPayload, _budget: usize) -> JsonValue {
        self.code_mode_result(payload)
    }

    /// Whether a Failure/TimedOut result rejects the JavaScript promise.
    /// A process exit status is returned data, even when it records failure;
    /// logging and continuation classification must still see that failure.
    fn code_mode_failure_is_error(&self) -> bool {
        true
    }
}

impl<T> ToolOutput for Box<T>
where
    T: ToolOutput + ?Sized,
{
    fn tool_failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        (**self).tool_failure()
    }

    fn log_preview(&self) -> String {
        (**self).log_preview()
    }

    fn log_output_stats(&self) -> Option<(usize, usize)> {
        (**self).log_output_stats()
    }

    fn success_for_logging(&self) -> bool {
        (**self).success_for_logging()
    }

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        (**self).outcome_for_logging()
    }

    fn outcome_context(&self) -> ToolOutputOutcomeContext {
        (**self).outcome_context()
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        (**self).sampling_request_signal()
    }

    fn deterministic_continuation_receipts(
        &self,
    ) -> Vec<TurnTimingDeterministicContinuationReceipt> {
        (**self).deterministic_continuation_receipts()
    }

    fn deterministic_continuation_owner_key(&self) -> Option<String> {
        (**self).deterministic_continuation_owner_key()
    }

    fn deterministic_continuation_content(&self) -> Vec<JsonValue> {
        (**self).deterministic_continuation_content()
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        (**self).projection_metadata()
    }

    fn requires_canonical_artifact(&self) -> bool {
        (**self).requires_canonical_artifact()
    }

    fn allows_generic_artifact_retention(&self) -> bool {
        (**self).allows_generic_artifact_retention()
    }

    fn model_delivery_unavailable(&self) -> bool {
        (**self).model_delivery_unavailable()
    }

    fn model_delivery_notice(&self) -> Option<&str> {
        (**self).model_delivery_notice()
    }

    fn canonical_result(&self, payload: &ToolPayload) -> Option<CanonicalToolResult> {
        (**self).canonical_result(payload)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        (**self).to_response_item(call_id, payload)
    }

    fn to_response_item_with_projection_metadata(
        &self,
        call_id: &str,
        payload: &ToolPayload,
    ) -> (ResponseInputItem, Option<ToolOutputProjectionMetadata>) {
        (**self).to_response_item_with_projection_metadata(call_id, payload)
    }

    fn post_tool_use_id(&self, call_id: &str) -> String {
        (**self).post_tool_use_id(call_id)
    }

    fn post_tool_use_input(&self, payload: &ToolPayload) -> Option<JsonValue> {
        (**self).post_tool_use_input(payload)
    }

    fn post_tool_use_cwd(&self) -> Option<codex_utils_path_uri::PathUri> {
        (**self).post_tool_use_cwd()
    }

    fn post_tool_use_response(&self, call_id: &str, payload: &ToolPayload) -> Option<JsonValue> {
        (**self).post_tool_use_response(call_id, payload)
    }

    fn code_mode_result(&self, payload: &ToolPayload) -> JsonValue {
        (**self).code_mode_result(payload)
    }

    fn code_mode_result_with_budget(&self, payload: &ToolPayload, budget: usize) -> JsonValue {
        (**self).code_mode_result_with_budget(payload, budget)
    }

    fn code_mode_failure_is_error(&self) -> bool {
        (**self).code_mode_failure_is_error()
    }
}

#[derive(Clone)]
pub struct JsonToolOutput {
    value: JsonValue,
    model_value: Option<JsonValue>,
    canonical_artifact_required: bool,
    sampling_signal: Option<JsonValue>,
    success: Option<bool>,
    outcome: Option<ToolOutputOutcome>,
    skip_disposition: Option<ToolOutputSkipDisposition>,
    serialized: Arc<OnceLock<Arc<str>>>,
    code_mode_failure_as_data: bool,
}

impl std::fmt::Debug for JsonToolOutput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JsonToolOutput")
            .field("value", &self.value)
            .field("model_value", &self.model_value)
            .field(
                "canonical_artifact_required",
                &self.canonical_artifact_required,
            )
            .field("sampling_signal", &self.sampling_signal)
            .field("success", &self.success)
            .field("outcome", &self.outcome)
            .field("skip_disposition", &self.skip_disposition)
            .field("code_mode_failure_as_data", &self.code_mode_failure_as_data)
            .finish()
    }
}

impl PartialEq for JsonToolOutput {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
            && self.model_value == other.model_value
            && self.canonical_artifact_required == other.canonical_artifact_required
            && self.sampling_signal == other.sampling_signal
            && self.success == other.success
            && self.outcome == other.outcome
            && self.skip_disposition == other.skip_disposition
            && self.code_mode_failure_as_data == other.code_mode_failure_as_data
    }
}

impl JsonToolOutput {
    /// Borrow the canonical JSON without creating another retained copy.
    pub fn value(&self) -> &JsonValue {
        &self.value
    }

    pub fn new(value: JsonValue) -> Self {
        Self {
            value,
            model_value: None,
            canonical_artifact_required: false,
            sampling_signal: None,
            success: Some(true),
            outcome: None,
            skip_disposition: None,
            serialized: Arc::new(OnceLock::new()),
            code_mode_failure_as_data: false,
        }
    }

    pub fn with_success(value: JsonValue, success: Option<bool>) -> Self {
        Self {
            value,
            model_value: None,
            canonical_artifact_required: false,
            sampling_signal: None,
            success,
            outcome: None,
            skip_disposition: None,
            serialized: Arc::new(OnceLock::new()),
            code_mode_failure_as_data: false,
        }
    }

    pub fn skipped(value: JsonValue) -> Self {
        Self {
            value,
            model_value: None,
            canonical_artifact_required: false,
            sampling_signal: None,
            success: Some(false),
            outcome: Some(ToolOutputOutcome::Skipped),
            skip_disposition: None,
            serialized: Arc::new(OnceLock::new()),
            code_mode_failure_as_data: false,
        }
    }

    pub fn skipped_with_disposition(
        value: JsonValue,
        disposition: ToolOutputSkipDisposition,
    ) -> Self {
        Self {
            value,
            model_value: None,
            canonical_artifact_required: false,
            sampling_signal: None,
            success: Some(false),
            outcome: Some(ToolOutputOutcome::Skipped),
            skip_disposition: Some(disposition),
            serialized: Arc::new(OnceLock::new()),
            code_mode_failure_as_data: false,
        }
    }

    /// Return structured partial/failure data to JS without changing the logged
    /// outcome or allowing it to certify successful final delivery.
    pub fn with_code_mode_failure_as_data(mut self) -> Self {
        self.code_mode_failure_as_data = true;
        self
    }

    /// Override only model presentation; JS, hooks and canonical retention stay raw.
    pub fn with_model_value(mut self, value: JsonValue) -> Self {
        self.model_value = Some(value);
        self.serialized = Arc::new(OnceLock::new());
        self
    }

    /// Keep omitted producer content recoverable even when its preview fits inline.
    pub fn with_recoverable_model_value(mut self, value: JsonValue) -> Self {
        self.canonical_artifact_required = value != self.value;
        self.with_model_value(value)
    }

    /// Private evidence metadata, independent of presentation and artifact IDs.
    pub fn with_sampling_request_signal(mut self, signal: JsonValue) -> Self {
        self.sampling_signal = Some(signal);
        self
    }

    fn serialized(&self) -> &Arc<str> {
        self.serialized
            .get_or_init(|| Arc::from(self.model_value.as_ref().unwrap_or(&self.value).to_string()))
    }
}

impl ToolOutputProjectionMetadata {
    pub fn from_json(value: &JsonValue, success: bool, requested_limit: Option<usize>) -> Self {
        Self::from_json_with_serialized(value, success, requested_limit, Arc::from(value.to_string()))
    }

    fn from_json_with_serialized(
        value: &JsonValue,
        success: bool,
        requested_limit: Option<usize>,
        serialized: Arc<str>,
    ) -> Self {
        Self {
            outcome: if success {
                ToolOutputOutcome::Success
            } else {
                ToolOutputOutcome::Failure
            },
            diagnostic_class: ToolOutputDiagnosticClass::Normal,
            fragments: Vec::new(),
            spillable_text: vec![serialized],
            essential_inline: essential_projection_fields(value),
            requested_limit,
            predetermined_ranges: Vec::new(),
            predetermined_json_pointers: Vec::new(),
        }
    }

    /// Merges control-plane fields from a canonical JSON result into the
    /// bounded inline projection without copying its spillable payload.
    /// Existing and incoming array entries must identify the same source indexes.
    pub fn merge_essential_from_json(&mut self, value: &JsonValue) {
        self.merge_essential_fields(essential_projection_fields(value));
    }

    /// Array entries in both projections must identify the same source indexes.
    pub fn merge_essential_fields(&mut self, fields: JsonValue) {
        merge_projection_values(&mut self.essential_inline, fields);
    }
}

/// Returns the small control-plane subset that must survive model projection
/// and wrapper conversion. Payload arrays and text remain spillable unless the
/// producer gives them one of these explicit semantic identities.
pub fn essential_projection_fields(value: &JsonValue) -> JsonValue {
    // Producer-owned metadata is merged separately. Bound both the bytes we
    // retain and the nodes we inspect; discarded payload spends only work.
    let mut budget = ControlProjectionBudget {
        bytes: 8192,
        work: 8192,
    };
    essential_projection_fields_bounded(value, 0, &mut budget)
}

const CONTROL_VALUE_MAX_BYTES: usize = 2048;
// A single wide payload cannot monopolize traversal of its sibling envelopes.
const CONTROL_PROJECTION_MAX_OBJECT_FIELDS: usize = 1024;

struct ControlProjectionBudget {
    bytes: usize,
    work: usize,
}

impl ControlProjectionBudget {
    fn visit(&mut self) -> bool {
        if self.work == 0 || self.bytes < 2 {
            return false;
        }
        self.work -= 1;
        true
    }
}

fn charge_control_bytes(remaining: &mut usize, bytes: usize) -> Option<()> {
    *remaining = remaining.checked_sub(bytes)?;
    Some(())
}

fn control_json_string_bytes(text: &str, limit: usize) -> Option<usize> {
    if text.len().saturating_add(2) > limit {
        return None;
    }
    let mut bytes = text.len() + 2;
    for byte in text.bytes() {
        bytes += match byte {
            b'"' | b'\\' | b'\x08' | b'\t' | b'\n' | b'\x0c' | b'\r' => 1,
            0..=31 => 5,
            _ => 0,
        };
        if bytes > limit {
            return None;
        }
    }
    Some(bytes)
}

fn charge_small_control_value(value: &JsonValue, depth: usize, remaining: &mut usize) -> Option<()> {
    if depth > 4 {
        return None;
    }
    match value {
        JsonValue::String(text) => {
            let bytes = control_json_string_bytes(text, *remaining)?;
            charge_control_bytes(remaining, bytes)
        }
        JsonValue::Array(values) if values.len() <= 16 => {
            charge_control_bytes(remaining, 2 + values.len().saturating_sub(1))?;
            for value in values {
                charge_small_control_value(value, depth + 1, remaining)?;
            }
            Some(())
        }
        JsonValue::Object(fields) if fields.len() <= 16 => {
            charge_control_bytes(remaining, 2 + fields.len().saturating_sub(1))?;
            for (key, value) in fields {
                charge_control_bytes(remaining, 1)?;
                let bytes = control_json_string_bytes(key, *remaining)?;
                charge_control_bytes(remaining, bytes)?;
                charge_small_control_value(value, depth + 1, remaining)?;
            }
            Some(())
        }
        JsonValue::Array(_) | JsonValue::Object(_) => None,
        JsonValue::Null | JsonValue::Bool(true) => charge_control_bytes(remaining, 4),
        JsonValue::Bool(false) => charge_control_bytes(remaining, 5),
        JsonValue::Number(number) => charge_control_bytes(remaining, number.as_str().len()),
    }
}

fn insert_projected_control(
    projected: &mut serde_json::Map<String, JsonValue>,
    key: &str,
    value: &JsonValue,
    essential: bool,
    depth: usize,
    budget: &mut ControlProjectionBudget,
) {
    // Reserve a colon and a separator (even for the first retained field).
    let Some(key_bytes) = control_json_string_bytes(key, budget.bytes.saturating_sub(2)) else {
        return;
    };
    let available = budget.bytes - key_bytes - 2;
    if essential {
        let limit = CONTROL_VALUE_MAX_BYTES.min(available);
        let mut remaining = limit;
        if charge_small_control_value(value, 0, &mut remaining).is_some() {
            budget.bytes = available - (limit - remaining);
            projected.insert(key.to_owned(), value.clone());
            return;
        }
    }
    if !value.is_object() && !value.is_array() {
        return;
    }
    let before = budget.bytes;
    budget.bytes = available;
    let nested = essential_projection_fields_bounded(value, depth + 1, budget);
    if is_empty_projection(&nested) {
        budget.bytes = before;
    } else {
        projected.insert(key.to_owned(), nested);
    }
}

fn essential_projection_fields_bounded(
    value: &JsonValue,
    depth: usize,
    budget: &mut ControlProjectionBudget,
) -> JsonValue {
    if !budget.visit() || depth > 16 {
        return JsonValue::Null;
    }
    match value {
        JsonValue::Object(object) => {
            let before = budget.bytes;
            budget.bytes -= 2;
            let mut projected = serde_json::Map::new();
            // Give native continuation spellings the first claim on the
            // work and byte budgets, regardless of their position.
            if object.len() > CONTROL_PROJECTION_MAX_OBJECT_FIELDS {
                for &key in PRIORITY_CONTINUATION_IDS
                    .iter()
                    .chain(CURSOR_CONTROL_KEYS)
                    .chain(ESSENTIAL_CONTROL_KEYS)
                {
                    if !budget.visit() {
                        break;
                    }
                    if let Some(value) = object.get(key) {
                        insert_projected_control(&mut projected, key, value, true, depth, budget);
                    }
                }
            }
            let mut ordinary = Vec::new();
            for (key, value) in object.iter().take(CONTROL_PROJECTION_MAX_OBJECT_FIELDS) {
                if !budget.visit() {
                    break;
                }
                if is_essential_key(key) {
                    if !projected.contains_key(key) {
                        insert_projected_control(&mut projected, key, value, true, depth, budget);
                    }
                } else if key != "structuredContent" && (value.is_object() || value.is_array()) {
                    ordinary.push((key, value));
                }
            }
            if let Some(structured) = object.get("structuredContent") {
                insert_projected_control(
                    &mut projected, "structuredContent", structured, false, depth, budget,
                );
            }
            for (key, value) in ordinary {
                if budget.bytes < 2 || budget.work == 0 {
                    break;
                }
                insert_projected_control(&mut projected, key, value, false, depth, budget);
            }
            if projected.is_empty() {
                budget.bytes = before;
            }
            JsonValue::Object(projected)
        }
        JsonValue::Array(values) => {
            // Null placeholders retain source indexes. Reserve their space
            // before walking children and refund it when the array is omitted.
            let before = budget.bytes;
            let placeholders = values.len().saturating_mul(5).saturating_add(2);
            if placeholders > budget.bytes {
                return JsonValue::Null;
            }
            budget.bytes -= placeholders;
            let mut projected = Vec::new();
            for (index, value) in values.iter().enumerate() {
                if budget.bytes < 2 || budget.work == 0 {
                    break;
                }
                if value.is_object() || value.is_array() {
                    let nested = essential_projection_fields_bounded(value, depth + 1, budget);
                    if !is_empty_projection(&nested) {
                        projected.resize(index, JsonValue::Null);
                        projected.push(nested);
                    }
                } else {
                    budget.work -= 1;
                }
            }
            if projected.is_empty() {
                budget.bytes = before;
                JsonValue::Null
            } else {
                projected.resize(values.len(), JsonValue::Null);
                JsonValue::Array(projected)
            }
        }
        _ => JsonValue::Null,
    }
}

fn merge_projection_values(target: &mut JsonValue, incoming: JsonValue) {
    match (target, incoming) {
        (JsonValue::Object(target), JsonValue::Object(incoming)) => {
            for (key, value) in incoming {
                match target.get_mut(&key) {
                    Some(existing) => merge_projection_values(existing, value),
                    None => {
                        target.insert(key, value);
                    }
                }
            }
        }
        (JsonValue::Array(target), JsonValue::Array(incoming)) => {
            let shared = target.len().min(incoming.len());
            let mut incoming = incoming.into_iter();
            for (existing, value) in target.iter_mut().take(shared).zip(incoming.by_ref()) {
                merge_projection_values(existing, value);
            }
            target.extend(incoming);
        }
        (target, incoming) if is_empty_projection(target) => *target = incoming,
        _ => {}
    }
}

fn is_empty_projection(value: &JsonValue) -> bool {
    matches!(value, JsonValue::Null)
        || matches!(value, JsonValue::Object(object) if object.is_empty())
        || matches!(value, JsonValue::Array(values) if values.is_empty())
}

// Arbitrary identifier spellings are best-effort within the general scan.
const PRIORITY_CONTINUATION_IDS: &[&str] = &[
    "id",
    "session_id",
    "sessionId",
    "process_id",
    "processId",
    "artifact_id",
    "artifactId",
];

const CURSOR_CONTROL_KEYS: &[&str] = &[
    "cursor",
    "nextCursor",
    "next_cursor",
    "nextcursor",
    "nextCursors",
    "next_cursors",
    "nextcursors",
    "previousCursor",
    "previous_cursor",
    "previouscursor",
];

const ESSENTIAL_CONTROL_KEYS: &[&str] = &[
    "abort_reason",
    "aborted",
    "abortreason",
    "action",
    "agent_status",
    "attempt_state",
    "command_was_executed",
    "complete",
    "content_identity",
    "coverage_status",
    "effective_walk_options",
    "error",
    "failure_signature",
    "gate",
    "gates",
    "index_status",
    "lease_state",
    "limits_clamped",
    "matched_tests",
    "next_action",
    "next_required_action",
    "nextrequiredaction",
    "not_exercised",
    "omitted_count",
    "omitted_error_count",
    "omitted_item_counts",
    "omitted_result_count",
    "omittedcount",
    "omittederrorcount",
    "omittedresultcount",
    "outcome",
    "pending_gates",
    "previous_status",
    "process_status",
    "raw_output_artifact_retention_limit_hit",
    "raw_output_artifact_retention_limit_reason",
    "remaining_count",
    "remaining_match_count",
    "remaining_result_count",
    "remainingcount",
    "remainingmatchcount",
    "remainingresultcount",
    "retention_limit_hit",
    "retention_limit_reason",
    "retentionlimithit",
    "retentionlimitreason",
    "selected_test_count",
    "search_complete",
    "state",
    "state_revision",
    "status",
    "truncated",
    "truncated_count",
    "truncatedcount",
    "unchanged",
    "unresolved_gates",
];

fn is_essential_key(key: &str) -> bool {
    key == "id"
        || key.ends_with("_id")
        || key.ends_with("Id")
        || CURSOR_CONTROL_KEYS
            .iter()
            .chain(ESSENTIAL_CONTROL_KEYS)
            .any(|candidate| key.eq_ignore_ascii_case(candidate))
}

impl ToolOutput for JsonToolOutput {
    fn tool_failure(&self) -> Option<codex_protocol::tool_failure::ToolFailure> {
        self.value.get("tool_failure")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }


    fn code_mode_failure_is_error(&self) -> bool {
        !self.code_mode_failure_as_data
    }

    fn requires_canonical_artifact(&self) -> bool {
        self.canonical_artifact_required
    }

    fn log_preview(&self) -> String {
        if let Some(serialized) = self.serialized.get() {
            return telemetry_preview(serialized);
        }
        telemetry_preview_json(self.model_value.as_ref().unwrap_or(&self.value))
            .unwrap_or_else(|error| error.to_string())
    }

    fn success_for_logging(&self) -> bool {
        self.success.unwrap_or(true)
    }

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        self.outcome.unwrap_or_else(|| {
            if self.success.unwrap_or(true) {
                ToolOutputOutcome::Success
            } else {
                ToolOutputOutcome::Failure
            }
        })
    }

    fn outcome_context(&self) -> ToolOutputOutcomeContext {
        match self.outcome_for_logging() {
            ToolOutputOutcome::Skipped => ToolOutputOutcomeContext::skipped(self.skip_disposition),
            outcome => ToolOutputOutcomeContext::new(outcome),
        }
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        if let Some(signal) = &self.sampling_signal {
            return Some(signal.clone());
        }
        let context = self.outcome_context();
        let failure_evidence = match context.outcome {
            ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut => true,
            ToolOutputOutcome::Skipped => {
                context.skip_disposition
                    == Some(ToolOutputSkipDisposition::BlockingRequiredOperation)
            }
            ToolOutputOutcome::Success | ToolOutputOutcome::Yielded => false,
        };
        if !failure_evidence {
            return None;
        }
        self.value
            .get("failure_signature")
            .and_then(JsonValue::as_str)
            .filter(|fingerprint| !fingerprint.is_empty())
            .map(|fingerprint| {
                serde_json::json!({
                    "failure": { "fingerprint": fingerprint },
                })
            })
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        let mut metadata = ToolOutputProjectionMetadata::from_json_with_serialized(
            &self.value,
            self.success.unwrap_or(true),
            None,
            Arc::clone(self.serialized()),
        );
        metadata.outcome = self.outcome_for_logging();
        Some(metadata)
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        Some(CanonicalToolResult::json(self.value.clone()))
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        let output = FunctionCallOutputPayload {
            body: FunctionCallOutputBody::Text(self.serialized().to_string()),
            success: self.success,
        };

        if matches!(payload, ToolPayload::Custom { .. }) {
            return ResponseInputItem::CustomToolCallOutput {
                call_id: call_id.to_string(),
                name: None,
                output,
            };
        }

        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output,
        }
    }

    fn post_tool_use_response(&self, _call_id: &str, _payload: &ToolPayload) -> Option<JsonValue> {
        Some(self.value.clone())
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        self.value.clone()
    }
}

impl ToolOutputProjectionMetadata {
    /// Build metadata from the immutable native MCP result and its raw JSON.
    pub fn from_mcp_json(result: &codex_protocol::mcp::CallToolResult, value: &JsonValue) -> Self {
        let serialized: Arc<str> = Arc::from(value.to_string());
        let mut fragments = Vec::new();
        if result.is_error == Some(true) {
            fragments.push(ToolOutputProjectionFragment::new(
                ToolOutputProjectionFragmentKind::ErrorOrDiagnostic,
                "MCP tool result reported is_error=true",
            ));
        }
        fragments.push(ToolOutputProjectionFragment::new(
            ToolOutputProjectionFragmentKind::ContextualSpillableText,
            Arc::clone(&serialized),
        ));
        Self {
            outcome: if result.success() {
                ToolOutputOutcome::Success
            } else {
                ToolOutputOutcome::Failure
            },
            diagnostic_class: if result.is_error == Some(true) {
                ToolOutputDiagnosticClass::HighSignal
            } else {
                ToolOutputDiagnosticClass::Normal
            },
            fragments,
            spillable_text: vec![serialized],
            essential_inline: {
                let mut essential = serde_json::json!({
                    "is_error": result.is_error,
                    "content_items": result.content.len(),
                    "has_structured_content": result.structured_content.is_some(),
                    "has_meta": result.meta.is_some(),
                });
                merge_projection_values(&mut essential, essential_projection_fields(value));
                essential
            },
            requested_limit: None,
            predetermined_ranges: Vec::new(),
            predetermined_json_pointers: Vec::new(),
        }
    }
}

impl ToolOutput for codex_protocol::mcp::CallToolResult {
    fn log_preview(&self) -> String {
        if self.structured_content.as_ref().is_none_or(JsonValue::is_null)
            && self.content.iter().all(|item| item["type"] == "text"
                && item["text"].is_string()
                && item.get("_meta").and_then(|meta| meta.get("codex/encryptedContent"))
                    .and_then(JsonValue::as_bool) != Some(true))
        {
            // This provider shape is just a newline join. Borrow text directly
            // instead of constructing and flattening a full provider payload.
            let error = (!self.success()).then_some("MCP tool reported an error.");
            return telemetry_preview_joined_parts(error.into_iter().chain(
                self.content.iter().filter_map(|item| item["text"].as_str()),
            )).unwrap_or_default();
        }
        let output = self.as_function_call_output_payload();
        telemetry_preview_body(&output.body).unwrap_or_else(|| {
            telemetry_preview_json(&output).unwrap_or_else(|error| error.to_string())
        })
    }

    fn success_for_logging(&self) -> bool {
        self.success()
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        let value = serde_json::to_value(self).ok()?;
        Some(ToolOutputProjectionMetadata::from_mcp_json(self, &value))
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        serde_json::to_value(self)
            .ok()
            .map(CanonicalToolResult::json)
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        ResponseInputItem::McpToolCallOutput {
            call_id: call_id.to_string(),
            output: self.clone(),
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        serde_json::to_value(self).unwrap_or_else(|err| {
            JsonValue::String(format!("failed to serialize mcp result: {err}"))
        })
    }
}

fn response_input_to_code_mode_result(response: ResponseInputItem) -> JsonValue {
    match response {
        ResponseInputItem::Message { content, .. } => content_items_to_code_mode_result(
            content
                .into_iter()
                .map(|item| match item {
                    codex_protocol::models::ContentItem::InputText { text }
                    | codex_protocol::models::ContentItem::OutputText { text }
                    | codex_protocol::models::ContentItem::Refusal { refusal: text } => {
                        FunctionCallOutputContentItem::InputText { text }
                    }
                    codex_protocol::models::ContentItem::InputImage { image_url, detail, .. } => {
                        FunctionCallOutputContentItem::InputImage {
                            image_url,
                            detail: detail.or(Some(DEFAULT_IMAGE_DETAIL)),
                        }
                    }
                })
                .collect::<Vec<_>>(),
        ),
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => match output.body {
            FunctionCallOutputBody::Text(text) => JsonValue::String(text),
            FunctionCallOutputBody::ContentItems(items) => {
                content_items_to_code_mode_result(items)
            }
        },
        ResponseInputItem::ToolSearchOutput {
            status,
            execution,
            tools,
            omitted_result_count,
            ..
        } => serde_json::json!({
            "status": status,
            "execution": execution,
            "tools": tools,
            "omitted_result_count": omitted_result_count,
        }),
        ResponseInputItem::McpToolCallOutput { output, .. } => serde_json::to_value(output)
            .unwrap_or_else(|err| {
                JsonValue::String(format!("failed to serialize mcp result: {err}"))
            }),
    }
}

fn content_items_to_code_mode_result(items: Vec<FunctionCallOutputContentItem>) -> JsonValue {
    if items.iter().any(|item| {
        matches!(item, FunctionCallOutputContentItem::InputImage { image_url, .. }
            if !image_url.trim().is_empty())
    }) {
        // Keep media typed and ordered for the JS caller. The caller chooses
        // whether to emit the image; converting to text here loses that choice.
        let content = items
            .into_iter()
            .filter_map(|item| {
                let mut fields = serde_json::Map::new();
                match item {
                    FunctionCallOutputContentItem::InputText { text } if !text.trim().is_empty() => {
                        fields.insert("type".into(), JsonValue::String("input_text".into()));
                        fields.insert("text".into(), JsonValue::String(text));
                    }
                    FunctionCallOutputContentItem::InputImage { image_url, detail }
                        if !image_url.trim().is_empty() =>
                    {
                        fields.insert("type".into(), JsonValue::String("input_image".into()));
                        fields.insert("image_url".into(), JsonValue::String(image_url));
                        if let Some(detail) = detail {
                            fields.insert("detail".into(), serde_json::json!(detail));
                        }
                    }
                    _ => return None, // Includes opaque encrypted content.
                }
                Some(JsonValue::Object(fields))
            })
            .collect();
        let mut result = serde_json::Map::new();
        result.insert("content".into(), JsonValue::Array(content));
        return JsonValue::Object(result);
    }

    let mut output = String::new();
    for text in items.iter().filter_map(|item| match item {
        FunctionCallOutputContentItem::InputText { text } if !text.trim().is_empty() => {
            Some(text.as_str())
        }
        _ => None,
    }) {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(text);
    }
    JsonValue::String(output)
}

/// Render only the prefix telemetry can retain, without flattening the body.
pub fn telemetry_preview_body(body: &FunctionCallOutputBody) -> Option<String> {
    match body {
        FunctionCallOutputBody::Text(text) => Some(telemetry_preview(text)),
        FunctionCallOutputBody::ContentItems(items) => telemetry_preview_text_parts(
            items.iter().filter_map(|item| match item {
                FunctionCallOutputContentItem::InputText { text } => Some(text.as_str()),
                _ => None,
            }),
        ),
    }
}

pub fn telemetry_preview_text_parts<'a>(
    parts: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let limit = TELEMETRY_PREVIEW_MAX_BYTES + 4;
    let mut prefix = String::with_capacity(limit);
    let mut remaining = limit;
    for part in parts {
        let inspected = part.floor_char_boundary(part.len().min(remaining.saturating_sub(1)));
        let Some((index, first)) = part[..inspected]
            .char_indices()
            .find(|(_, character)| !character.is_whitespace())
        else {
            if inspected < part.len() || remaining == 0 {
                // The rest might be nonblank. Do not claim it was examined.
                return Some(format_telemetry_preview(&prefix, /*source_incomplete*/ true));
            }
            remaining -= inspected + 1;
            continue;
        };
        remaining -= index + first.len_utf8() + 1;
        if !prefix.is_empty() {
            prefix.push('\n');
        }
        let available = limit - prefix.len();
        let kept = part.floor_char_boundary(part.len().min(available));
        prefix.push_str(&part[..kept]);
        if kept < part.len() || prefix.len() > TELEMETRY_PREVIEW_MAX_BYTES {
            return Some(format_telemetry_preview(&prefix, /*source_incomplete*/ true));
        }
    }
    (!prefix.is_empty()).then(|| telemetry_preview(&prefix))
}

fn telemetry_preview_joined_parts<'a>(
    parts: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    // Four extra bytes admit any UTF-8 character straddling the preview limit
    // and let the existing formatter distinguish a truncated prefix exactly.
    let limit = TELEMETRY_PREVIEW_MAX_BYTES + 4;
    let mut prefix = String::with_capacity(limit);
    let mut found = false;
    for part in parts {
        if found {
            prefix.push('\n');
        }
        found = true;
        let available = limit.saturating_sub(prefix.len());
        prefix.push_str(&part[..part.floor_char_boundary(available.min(part.len()))]);
        if prefix.len() > TELEMETRY_PREVIEW_MAX_BYTES {
            break;
        }
    }
    found.then(|| telemetry_preview(&prefix))
}

/// Stop JSON serialization once enough bytes exist to reproduce the preview.
pub fn telemetry_preview_json(value: &impl Serialize) -> Result<String, serde_json::Error> {
    struct PrefixWriter {
        bytes: Vec<u8>,
        overflowed: bool,
    }
    impl std::io::Write for PrefixWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let available = (TELEMETRY_PREVIEW_MAX_BYTES + 4).saturating_sub(self.bytes.len());
            self.bytes.extend_from_slice(&bytes[..bytes.len().min(available)]);
            if bytes.len() > available {
                self.overflowed = true;
                return Err(std::io::Error::other("telemetry prefix complete"));
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = PrefixWriter {
        bytes: Vec::with_capacity(TELEMETRY_PREVIEW_MAX_BYTES + 4),
        overflowed: false,
    };
    let result = serde_json::to_writer(&mut writer, value);
    if !writer.overflowed {
        result?;
    }
    // A partial final code point is beyond the retained preview boundary.
    let prefix = String::from_utf8_lossy(&writer.bytes);
    Ok(telemetry_preview(&prefix))
}

pub fn telemetry_preview(content: &str) -> String {
    format_telemetry_preview(content, /*source_incomplete*/ false)
}

fn format_telemetry_preview(content: &str, source_incomplete: bool) -> String {
    let truncated_slice = &content[..content.floor_char_boundary(TELEMETRY_PREVIEW_MAX_BYTES)];
    let truncated_by_bytes = source_incomplete || truncated_slice.len() < content.len();
    if !truncated_by_bytes
        && content
            .lines()
            .take(TELEMETRY_PREVIEW_MAX_LINES + 1)
            .count()
            <= TELEMETRY_PREVIEW_MAX_LINES
    {
        return content.to_string();
    }

    let mut preview = String::new();
    let mut lines_iter = truncated_slice.lines();
    for idx in 0..TELEMETRY_PREVIEW_MAX_LINES {
        match lines_iter.next() {
            Some(line) => {
                if idx > 0 {
                    preview.push('\n');
                }
                preview.push_str(line);
            }
            None => break,
        }
    }
    if preview.len() < truncated_slice.len()
        && truncated_slice
            .as_bytes()
            .get(preview.len())
            .is_some_and(|byte| *byte == b'\n')
    {
        preview.push('\n');
    }

    if !preview.is_empty() && !preview.ends_with('\n') {
        preview.push('\n');
    }
    preview.push_str(TELEMETRY_PREVIEW_TRUNCATION_NOTICE);

    preview
}
