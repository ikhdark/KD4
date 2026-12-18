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
