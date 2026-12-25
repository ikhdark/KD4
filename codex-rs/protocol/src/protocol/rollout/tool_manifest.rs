//! Defines the persisted tool surface of a model request.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use ts_rs::TS;

/// Canonical tool surface used for a model request.
///
/// The first occurrence of a hash carries either `manifest` or a delta from
/// `base_hash`. Later occurrences carry only `hash` and act as references.
/// Legacy records with a required `manifest` field remain valid full entries.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
pub struct ToolManifestItem {
    pub hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<ToolManifestDeltaEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<ToolManifestDeltaRemoval>,
}

impl ToolManifestItem {
    pub fn full(hash: String, manifest: Value) -> Self {
        Self {
            hash,
            manifest: Some(manifest),
            base_hash: None,
            added: Vec::new(),
            removed: Vec::new(),
        }
    }

    pub fn reference(hash: String) -> Self {
        Self {
            hash,
            manifest: None,
            base_hash: None,
            added: Vec::new(),
            removed: Vec::new(),
        }
    }

    pub fn delta(
        hash: String,
        base_hash: String,
        added: Vec<ToolManifestDeltaEntry>,
        removed: Vec<ToolManifestDeltaRemoval>,
    ) -> Self {
        Self {
            hash,
            manifest: None,
            base_hash: Some(base_hash),
            added,
            removed,
        }
    }

    pub fn is_reference(&self) -> bool {
        self.manifest.is_none() && self.base_hash.is_none()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
pub struct ToolManifestDeltaEntry {
    pub collection: String,
    pub name: String,
    pub index: usize,
    pub value: Value,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash, JsonSchema, TS)]
pub struct ToolManifestDeltaRemoval {
    pub collection: String,
    pub name: String,
}
