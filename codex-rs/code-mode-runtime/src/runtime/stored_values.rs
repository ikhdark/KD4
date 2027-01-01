//! Shared entry accounting and write application for cell storage, session
//! commits and snapshot recovery. Tombstones never become committed values.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use serde_json::Value as JsonValue;

use super::JsonByteCounter;

pub(crate) const MAX_SESSION_STORED_VALUES: usize = 256;
// One transaction can retire the entire previous store and fill it again.
pub(crate) const MAX_STORED_WRITES: usize = 2 * MAX_SESSION_STORED_VALUES;
/// Full rows are kept here for later decisions, with JSON escaping and receipts
/// beside the session's other values. It is written to disk with the session, so
/// it stays below the largest read batch; `store` names the limit when it refuses.
pub(crate) const MAX_SESSION_STORED_VALUE_BYTES: usize = 16 * 1024 * 1024;
/// Keys returned by one `listKeys` page when the caller does not ask.
pub(crate) const DEFAULT_LIST_KEYS_LIMIT: u64 = 32;
/// Largest `listKeys` page. A larger request is clamped to this and paged with
/// `next_after`, so the ceiling bounds one result without hiding any key.
/// Public so the tool contract can state the real number to the model.
pub const MAX_LIST_KEYS_LIMIT: u64 = 64;

#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ValueType {
    Null,
    Boolean,
    Number,
    String,
    Array,
    Object,
    /// Serialized as the source text of the function.
    Function,
}

/// A session value and the serialized size of its entry, measured once when
/// stored so later cells and commits never reserialize it.
#[derive(Clone, Debug)]
pub(crate) struct StoredValue {
    /// The actual stored JSON type, after serialization (including toJSON).
    pub(super) value_type: ValueType,
    pub(super) sources: Arc<[JsonValue]>,
    /// Stamped by the session commit owner. Old checkpoints may lack it.
    pub(crate) producer_cell: Option<Arc<str>>,
    /// Trusted display edit recipes captured from the tool-owned projector.
    /// Plain JSON values never infer or synthesize these registrations.
    pub(crate) presentation: Option<Arc<JsonValue>>,
    /// Immutable wire representation shared by loads and cell snapshots. A new
    /// allocation also identifies each write revision, including equal values.
    /// Each load parses a fresh JS value, so callers cannot mutate the store.
    pub(crate) serialized: Option<Arc<serde_json::value::RawValue>>,
    /// Transaction-only tombstone; never installed in the committed values map.
    pub(crate) deleted: bool,
    /// Serialized key, value and presentation bytes charged to the session limit.
    pub(crate) bytes: usize,
    /// Keys read by the producing cell. None means the bounded read set
    /// overflowed and the owner must compare the complete snapshot.
    pub(crate) read_dependencies: Option<Arc<HashSet<String>>>,
}

impl StoredValue {
    pub(crate) fn new(key: &str, value: JsonValue) -> Self {
        Self::from_json(key, &value)
    }

    pub(crate) fn from_json(key: &str, value: &JsonValue) -> Self {
        let serialized: Option<Arc<serde_json::value::RawValue>> =
            serde_json::value::to_raw_value(value).ok().map(Arc::from);
        let bytes = serialized
            .as_ref()
            .and_then(|json| {
                stored_value_entry_bytes(key, &JsonValue::Null)
                    .checked_sub(4)
                    .and_then(|key_bytes| key_bytes.checked_add(json.get().len()))
            })
            .unwrap_or(usize::MAX);
        Self {
            bytes,
            value_type: match value {
                JsonValue::Null => ValueType::Null,
                JsonValue::Bool(_) => ValueType::Boolean,
                JsonValue::Number(_) => ValueType::Number,
                JsonValue::String(_) => ValueType::String,
                JsonValue::Array(_) => ValueType::Array,
                JsonValue::Object(_) => ValueType::Object,
            },
            producer_cell: None,
            sources: Arc::default(),
            presentation: None,
            serialized,
            deleted: false,
            read_dependencies: Some(Arc::new(HashSet::new())),
        }
    }

    pub(crate) fn deletion(key: &str) -> Self {
        let mut value = Self::new(key, JsonValue::Null);
        value.deleted = true;
        value
    }

    pub(crate) fn with_presentation(
        mut self,
        value: &JsonValue,
        presentation: Option<JsonValue>,
    ) -> Self {
        if let Some(presentation) = presentation {
            // Snapshot recovery rebuilds entries here too.
            if value.is_string() && super::stored_functions::is_record(&presentation) {
                self.value_type = ValueType::Function;
            }
            self.sources = super::storage_callbacks::source_refs(value, &presentation);
            let mut counter = JsonByteCounter::default();
            let bytes = serde_json::to_writer(&mut counter, &presentation)
                .map_or(usize::MAX, |()| counter.bytes);
            self.bytes = self.bytes.saturating_add(bytes);
            self.presentation = Some(Arc::new(presentation));
        }
        self
    }

    /// The source text of a stored function. None for data, including a stored string.
    pub(super) fn function_source(&self) -> Option<String> {
        matches!(self.value_type, ValueType::Function)
            .then(|| serde_json::from_str(self.serialized.as_deref()?.get()).ok())
            .flatten()
    }
}

pub(super) fn stored_value_entry_bytes(key: &str, value: &JsonValue) -> usize {
    let mut counter = JsonByteCounter::default();
    if serde_json::to_writer(&mut counter, key).is_err()
        || serde_json::to_writer(&mut counter, value).is_err()
    {
        return usize::MAX;
    }
    counter.bytes
}

pub(crate) fn stored_values_with_writes_within_limits(
    current: &HashMap<String, StoredValue>,
    writes: &HashMap<String, StoredValue>,
) -> bool {
    let entry_count = current
        .keys()
        .filter(|key| !writes.contains_key(*key))
        .count()
        + writes.values().filter(|value| !value.deleted).count();
    if writes.len() > MAX_STORED_WRITES || entry_count > MAX_SESSION_STORED_VALUES {
        return false;
    }

    current
        .iter()
        .filter(|(key, _)| !writes.contains_key(*key))
        .chain(writes.iter().filter(|(_, value)| !value.deleted))
        .try_fold(0usize, |total, (_, stored)| total.checked_add(stored.bytes))
        .is_some_and(|bytes| bytes <= MAX_SESSION_STORED_VALUE_BYTES)
}

pub(crate) fn apply_stored_value_writes(
    current: &mut HashMap<String, StoredValue>,
    writes: HashMap<String, StoredValue>,
) {
    for (key, mut value) in writes {
        if value.deleted {
            current.remove(&key);
        } else {
            value.read_dependencies = None;
            current.insert(key, value);
        }
    }
}

pub(super) const STORAGE_LIMIT_ADVICE: &str = concat!(
    "Inspect listKeys().usage and paged entry_bytes for charged bytes without loading values. ",
    "Reuse a superseded key or retire only obsolete keys with deleteStored. ",
    "Preserve completed results; do not rerun their producers.",
);

pub(crate) fn stored_value_limit_message() -> String {
    format!(
        "code mode session storage exceeds its limit of {MAX_SESSION_STORED_VALUES} entries or {MAX_SESSION_STORED_VALUE_BYTES} serialized bytes. {STORAGE_LIMIT_ADVICE}"
    )
}
