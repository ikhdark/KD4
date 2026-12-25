//! Defines the persisted result of a compaction.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde_json::Value;
use ts_rs::TS;

use crate::models::ResponseItem;

/// Half-open positions in the active source history, not the original rollout.
/// Null turn IDs explicitly preserve unknown ownership in older histories.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
pub struct CompactionTurnRange {
    pub start_index: usize,
    pub end_index_exclusive: usize,
    pub turn_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct CompactionOperation {
    /// The actual dispatch trigger, reason, implementation, phase and strategy.
    pub request: Value,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
pub struct CompactionSummarySource {
    pub source_index: usize,
    pub item_id: Option<String>,
    pub sha256: String,
    /// None for summaries predating provenance; never invent an ancestor.
    pub operation_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
pub struct CompactionProvenance {
    pub version: u8,
    pub operation_id: String,
    pub operation: CompactionOperation,
    pub thread_id: String,
    pub turn_id: String,
    pub source_window_id: Option<String>,
    /// The whole active vector was replaced, even when exact copies survive.
    pub start_index: usize,
    pub end_index_exclusive: usize,
    pub first_item_id: Option<String>,
    pub last_item_id: Option<String>,
    /// SHA-256 of serde_json's serialization of the source ResponseItem array.
    pub source_sha256: String,
    pub source_turns: Vec<CompactionTurnRange>,
    pub prior_summaries: Vec<CompactionSummarySource>,
    pub lineage_complete: bool,
    /// Observed source gaps; false is not certification of a complete rollout.
    pub incomplete_history: bool,
    pub summary_item_ids: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct CompactedItem {
    /// Replacement history carrying exactly one provider-native checkpoint.
    #[serde(deserialize_with = "deserialize_compaction_replacement")]
    pub replacement_history: Vec<ResponseItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<CompactionProvenance>,
    /// Monotonic position of this context window within the thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_number: Option<u64>,
    /// UUIDv7 identity of the first context window in this thread's window chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_window_id: Option<String>,
    /// UUIDv7 identity of the context window immediately before this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_window_id: Option<String>,
    /// UUIDv7 identity of this context window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
}

fn deserialize_compaction_replacement<'de, D>(
    deserializer: D,
) -> Result<Vec<ResponseItem>, D::Error>
where
    D: Deserializer<'de>,
{
    let history = Vec::<ResponseItem>::deserialize(deserializer)?;
    if history.iter().any(|item| matches!(item, ResponseItem::Other)) {
        return Err(serde::de::Error::custom(
            "replacement history contains an unknown response item type",
        ));
    }
    let mut checkpoints = history.iter().filter_map(|item| match item {
        ResponseItem::Compaction { encrypted_content, .. } => Some(encrypted_content),
        _ => None,
    });
    match (checkpoints.next(), checkpoints.next()) {
        (Some(content), None) if !content.trim().is_empty() => Ok(history),
        _ => Err(serde::de::Error::custom(
            "replacement history must contain exactly one nonblank native compaction checkpoint",
        )),
    }
}
