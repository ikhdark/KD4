//! Build lexical JSON addresses and validate semantic selectors against the payload.
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalJsonIndex;
use codex_tools::CanonicalJsonPointer;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::LogicalArtifactMetadata;
use crate::ToolOutputSelector;
use crate::ToolOutputSelectorResult;
use crate::selective_json;
use crate::selector::ranges::invalid_selector_result;
use crate::snapshot::authentication::validated_snapshot_range;

pub(super) const MAX_FULL_JSON_INDEX_BYTES: usize = 16 * 1024;

/// Index borrowed lexical values without collapsing duplicate decoded keys.
fn lexical_json_pointer_index(contents: &[u8]) -> Option<RawJsonPointerIndex> {
    struct Members<'a>(BTreeMap<String, Option<&'a serde_json::value::RawValue>>);
    impl<'de> Deserialize<'de> for Members<'de> {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Visitor;
            impl<'de> serde::de::Visitor<'de> for Visitor {
                type Value = Members<'de>;
                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("a JSON object with borrowed lexical values")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut members = BTreeMap::new();
                    while let Some((key, value)) =
                        map.next_entry::<String, &'de serde_json::value::RawValue>()?
                    {
                        members
                            .entry(key)
                            .and_modify(|entry| *entry = None)
                            .or_insert(Some(value));
                    }
                    Ok(Members(members))
                }
            }
            deserializer.deserialize_map(Visitor)
        }
    }
    fn visit(
        raw: &serde_json::value::RawValue,
        base: usize,
        pointer: String,
        depth: usize,
        index: &mut RawJsonPointerIndex,
    ) -> Option<()> {
        if depth > 128 {
            return None;
        }
        let text = raw.get();
        let start = text.as_ptr() as usize - base;
        let mut children = Vec::new();
        if text.starts_with('{') {
            let Members(values) = serde_json::from_str(text).ok()?;
            for (key, value) in values {
                let child = format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1"));
                if let Some(value) = value {
                    visit(value, base, child.clone(), depth + 1, index)?;
                } else {
                    index.ambiguous.insert(child.clone());
                }
                children.push(child);
            }
        } else if text.starts_with('[') {
            let values: Vec<&serde_json::value::RawValue> = serde_json::from_str(text).ok()?;
            for (position, value) in values.into_iter().enumerate() {
                let child = format!("{pointer}/{position}");
                visit(value, base, child.clone(), depth + 1, index)?;
                children.push(child);
            }
        }
        index.pointers.insert(
            pointer,
            CanonicalJsonPointer {
                range: CanonicalByteRange::new(start as u64, (start + text.len()) as u64),
                exact_bytes: text.len() as u64,
                direct_children: children,
                recovery_chunk_bytes: None,
            },
        );
        Some(())
    }
    let raw: &serde_json::value::RawValue = serde_json::from_slice(contents).ok()?;
    let mut index = RawJsonPointerIndex {
        pointers: BTreeMap::new(),
        ambiguous: BTreeSet::new(),
    };
    visit(
        raw,
        contents.as_ptr() as usize,
        String::new(),
        0,
        &mut index,
    )?;
    Some(index)
}

/// The index that a producer stores. The selector owner independently validates all
/// semantic requests, including ambiguity, before presenting decoded values.
pub fn raw_json_pointer_index(
    contents: &[u8],
) -> Option<BTreeMap<String, CanonicalJsonPointer>> {
    // Producer cache only; large selections get request-targeted indexes.
    if contents.len() > MAX_FULL_JSON_INDEX_BYTES { return None; }
    lexical_json_pointer_index(contents).map(|index| index.pointers)
}

impl LogicalArtifactMetadata {
    // Raw payloads derive addresses from authenticated bytes, not a sidecar.
    pub(super) fn derive_raw_json_addresses(&mut self, bytes: &[u8]) {
        self.json_pointers = CanonicalJsonIndex::from_wire_map(
            raw_json_pointer_index(bytes).unwrap_or_default(),
        );
        if !self.json_pointers.is_empty() {
            self.canonical_kind = codex_tools::CanonicalToolResultKind::Json;
        }
    }
}

pub(super) struct ValidatedJsonPointers {
    pub(super) metadata: LogicalArtifactMetadata,
    index: Option<RawJsonPointerIndex>,
    error: Option<String>,
    unavailable_targets: BTreeMap<String, String>,
}

const INCOMPLETE_JSON_HAS_NO_ADDRESSES: &str =
    "Incomplete JSON cannot establish unique semantic addresses; recover retained bytes.";

impl ValidatedJsonPointers {
    pub(super) fn new(metadata: &LogicalArtifactMetadata, bytes: &[u8]) -> Self {
        // Small complete indexes remain transaction-local and reusable. Large
        // documents use a bounded request-targeted index instead.
        let syntax = metadata.complete.then(|| selective_json::validate(bytes));
        let index = (matches!(syntax, Some(Ok(()))) && bytes.len() <= MAX_FULL_JSON_INDEX_BYTES)
            .then(|| lexical_json_pointer_index(bytes)).flatten();
        let failure = match syntax {
            Some(Err(error)) => Some(error.message()),
            Some(Ok(())) if index.is_none() => {
                selective_json::index(bytes, &[String::new()]).err().map(|error| error.message())
            }
            _ => None,
        };
        let mut validated = Self::with_index(metadata, bytes, index, None);
        if let Some(failure) = failure {
            validated.error = Some(failure);
        }
        validated
    }

    pub(super) fn for_selectors(metadata: &LogicalArtifactMetadata, bytes: &[u8], selectors: &[ToolOutputSelector]) -> Self {
        Self::for_selectors_cancellable(metadata, bytes, selectors, None, None)
    }

    pub(super) fn for_selectors_cancellable(
        metadata: &LogicalArtifactMetadata,
        bytes: &[u8],
        selectors: &[ToolOutputSelector],
        cancellation: Option<&CancellationToken>,
        syntax: Option<&selective_json::SnapshotJsonSyntax>,
    ) -> Self {
        let targets = selectors.iter().filter_map(|selector| match selector {
            ToolOutputSelector::JsonPointer { pointer } => Some(pointer.clone()),
            _ => None,
        }).collect::<Vec<_>>();
        if !metadata.complete {
            return Self::with_index(metadata, bytes, None, Some(&targets));
        }
        let cancelled = || cancellation.is_some_and(CancellationToken::is_cancelled);
        let cancelled = cancellation.map(|_| &cancelled as &dyn Fn() -> bool);
        match selective_json::index_with_cached_syntax(bytes, &targets, cancelled, syntax) {
            Ok((index, failed)) => {
                let mut validated = Self::with_index(metadata, bytes, Some(index), Some(&targets));
                validated.unavailable_targets = failed.into_iter()
                    .map(|(target, error)| (target, error.message())).collect();
                validated
            }
            Err(error) => {
                let mut validated = Self::with_index(metadata, bytes, None, Some(&targets));
                validated.error = Some(error.message());
                validated
            }
        }
    }

    fn with_index(
        metadata: &LogicalArtifactMetadata,
        bytes: &[u8],
        mut index: Option<RawJsonPointerIndex>,
        targets: Option<&[String]>,
    ) -> Self {
        let error = if !metadata.complete {
            Some(
                INCOMPLETE_JSON_HAS_NO_ADDRESSES,
            )
        } else if let Some(index) = &index {
            // Persisted pointers are only a cache. Hints may differ, but paths,
            // lexical extents and child relationships must describe these bytes.
            let matches = |key: &String, entry: &CanonicalJsonPointer| {
                index.ambiguous(key)
                    || index.pointers.get(key).is_some_and(|actual| {
                        entry.range == actual.range
                            && entry.exact_bytes == actual.exact_bytes
                            && match targets {
                                Some(targets) if !targets.contains(key) => true,
                                Some(_) => validated_snapshot_range(bytes, actual.range).is_ok_and(|value| {
                                    json_child_directory_matches(value, key, &entry.direct_children)
                                }),
                                None => {
                                    // Same children, not same order.
                                    let mut expected = entry.direct_children.iter().collect::<Vec<_>>();
                                    let mut found = actual.direct_children.iter().collect::<Vec<_>>();
                                    expected.sort_unstable();
                                    found.sort_unstable();
                                    expected == found
                                }
                            }
                    })
            };
            let mismatch = !metadata.json_pointers.is_empty()
                && if targets.is_some() {
                    // The selective index contains only examined addresses.
                    // Compare exactly those entries without expanding unrelated
                    // compact producer addresses or scanning a flat sidecar.
                    index.pointers.keys().any(|key| {
                        if index.ambiguous(key) {
                            return false;
                        }
                        if !targets.is_some_and(|targets| targets.contains(key)) {
                            let actual = &index.pointers[key];
                            return metadata.json_pointers.extent(key)
                                != Some((actual.range, actual.exact_bytes));
                        }
                        !metadata.json_pointers.address(key)
                            .is_some_and(|entry| matches(key, &entry))
                    })
                } else if let Some(entries) = metadata.json_pointers.wire_entries() {
                    entries.iter().any(|(key, entry)| !matches(key, entry))
                        || index.pointers.keys().any(|key| {
                            !index.ambiguous(key) && !entries.contains_key(key)
                        })
                } else {
                    metadata.json_pointers.entry_count() != index.pointers.len()
                        || index.pointers.keys().any(|key| {
                            !metadata.json_pointers.address(key)
                                .is_some_and(|entry| matches(key, &entry))
                        })
                };
            mismatch.then_some(selective_json::pointer_failure!(
                "Persisted JSON pointer index does not match the retained bytes"
            ))
        } else {
            Some(selective_json::pointer_failure!(target, "JSON semantic-address index is unavailable"))
        };
        let mut verified = metadata.clone();
        verified.json_pointers = CanonicalJsonIndex::from_wire_map(index
            .as_mut()
            .map(|index| std::mem::take(&mut index.pointers))
            .unwrap_or_default());
        Self {
            metadata: verified,
            index,
            error: error.map(str::to_owned),
            unavailable_targets: BTreeMap::new(),
        }
    }

    pub(super) fn invalid_result(&self, selector: &ToolOutputSelector) -> Option<ToolOutputSelectorResult> {
        let message = self.error(selector)?;
        let mut result = invalid_selector_result(selector.clone(), message);
        result.child_selectors = vec![ToolOutputSelector::Bytes {
            start: 0,
            end: self.metadata.retained_bytes,
        }];
        Some(result)
    }

    fn error(&self, selector: &ToolOutputSelector) -> Option<&str> {
        let ToolOutputSelector::JsonPointer { pointer } = selector else {
            return None;
        };
        if let Some(error) = self.unavailable_targets.get(pointer) {
            return Some(error);
        }
        self.error.as_deref().or_else(|| self.index.as_ref().filter(|index| index.ambiguous(pointer))
            .map(|_| selective_json::pointer_failure!(
                "JSON pointer is ambiguous because a decoded object member name is duplicated"
            )))
    }
}

/// Compare a persisted cache to the retained bytes without building a second
/// child directory in the selective index.
fn json_child_directory_matches(bytes: &[u8], pointer: &str, children: &[String]) -> bool {
    let mut expected = children.iter().map(String::as_str).collect::<BTreeSet<_>>();
    if expected.len() != children.len() {
        return false;
    }
    let max_name_bytes = children.iter().map(String::len).max().unwrap_or_default()
        .saturating_sub(pointer.len().saturating_add(1));
    selective_json::for_each_child(bytes, max_name_bytes, None, |key| {
        expected.remove(selective_json::child_pointer(pointer, key).as_str())
    }).is_ok_and(|complete| complete && expected.is_empty())
}

/// Borrowed lexical JSON addresses, with duplicate decoded names kept explicit.
pub(super) struct RawJsonPointerIndex {
    pub(crate) pointers: BTreeMap<String, CanonicalJsonPointer>,
    pub(crate) ambiguous: BTreeSet<String>,
}

impl RawJsonPointerIndex {
    pub(super) fn ambiguous(&self, pointer: &str) -> bool {
        self.ambiguous.iter().any(|path| {
            path == pointer
                || path
                    .strip_prefix(pointer)
                    .is_some_and(|tail| tail.starts_with('/'))
                || pointer
                    .strip_prefix(path)
                    .is_some_and(|tail| tail.starts_with('/'))
        })
    }
}
