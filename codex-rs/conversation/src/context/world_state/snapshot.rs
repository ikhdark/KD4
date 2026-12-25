//! Owns the persisted comparison state of all sections.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

use super::merge_patch::apply_merge_patch_value;
use super::merge_patch::create_merge_patch;

/// Compact comparison state for each model-visible world-state section.
#[derive(Clone, Debug, Default, PartialEq, Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct WorldStateSnapshot {
    pub(super) sections: BTreeMap<String, Arc<Value>>,
}

impl WorldStateSnapshot {
    pub fn rendered_extension(&self, id: &str) -> Option<&Value> {
        self.sections.get("_codex_extension_delivery")?.get(id)
    }
    pub fn section(&self, id: &str) -> Option<&Value> {
        self.sections.get(id).map(Arc::as_ref)
    }

    pub fn into_value(self) -> Value {
        Value::Object(
            self.sections
                .into_iter()
                .map(|(key, value)| (key, Arc::unwrap_or_clone(value)))
                .collect(),
        )
    }

    /// Returns the RFC 7386 merge patch that advances `previous` to `self`.
    pub fn merge_patch_from(&self, previous: &Self) -> Option<Value> {
        let mut patch = Map::new();
        for key in previous.sections.keys() {
            if !self.sections.contains_key(key) {
                patch.insert(key.clone(), Value::Null);
            }
        }
        for (key, current) in &self.sections {
            let change = match previous.sections.get(key) {
                Some(previous) if Arc::ptr_eq(previous, current) => None,
                Some(previous) => create_merge_patch(previous, current),
                None => Some(current.as_ref().clone()),
            };
            if let Some(change) = change {
                patch.insert(key.clone(), change);
            }
        }
        (!patch.is_empty()).then_some(Value::Object(patch))
    }

    pub fn apply_merge_patch(&mut self, patch: &Value) -> serde_json::Result<()> {
        let Value::Object(patch) = patch else {
            // Preserve deserialization errors and leave the snapshot untouched for
            // invalid top-level replacements, as the previous round trip did.
            *self = serde_json::from_value(patch.clone())?;
            return Ok(());
        };
        for (key, value) in patch {
            if value.is_null() {
                self.sections.remove(key);
            } else {
                apply_merge_patch_value(
                    Arc::make_mut(
                        self.sections.entry(key.clone()).or_insert_with(|| Arc::new(Value::Null))
                    ),
                    value,
                );
            }
        }
        Ok(())
    }
}
