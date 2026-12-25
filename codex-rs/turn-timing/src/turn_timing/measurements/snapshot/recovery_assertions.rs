//! Accepts a caller's recovery claims only where native evidence covers them.

use std::collections::BTreeMap;

use serde_json::Value;
use serde_json::json;

use super::referenced_necessity_label;
use super::super::AttemptRetention;
use super::super::Capture;

impl Capture {
    pub(super) fn recovery_assertions(&self, recovery: &mut Value) {
        if let Some(evidence) = &self.recovery_evidence {
                    if let Some(labels) = evidence.get("events").and_then(Value::as_array)
                        && let Some(events) = recovery["events"].as_array_mut()
                    {
                        let mut event_indices = BTreeMap::new();
                        for (index, event) in events.iter().enumerate() {
                            if let Some(id) = event["event_id"].as_str() {
                                event_indices.entry(id.to_owned())
        .and_modify(|index| *index = None)
        .or_insert(Some(index));
                            }
                        }
                        for label in labels {
                            if let Some(event) = label["event_id"].as_str()
                                .and_then(|id| event_indices.get(id).copied().flatten())
                                .and_then(|index| events.get_mut(index))
                                && let (Some(target), Some(source)) = (event.as_object_mut(), label.as_object())
                            {
                                for key in ["outcome","progress_evidence_ref","necessity","unnecessary","necessity_evidence_ref",
                "operation_id","duplicate_of"] {
        if let Some(value) = source.get(key) { target.insert(key.to_owned(), value.clone()); }
                                }
                            }
                        }
                    }
                    for key in ["critical_path", "model_time_attribution_complete",
                                "model_time_components_complete"] {
                        if let Some(value) = evidence.get(key) { recovery[key] = value.clone(); }
                    }
                }
        // A caller's completeness assertion cannot substitute for native
        // inventory coverage or a reference on each explicit assessment.
        let attempt_inventory_complete = recovery["scope_complete"] == true
                    && recovery["counter_saturated"] == false
                    && recovery["attempts"].as_array().is_some_and(|rows| rows.len() as u64 == self.actual_attempts);
        let necessity_complete = self.recovery_evidence.as_ref()
                    .is_none_or(|evidence| evidence["necessity_complete"] != false)
                    && attempt_inventory_complete
                    && recovery["events_complete"] == true
                    && recovery["attempts"].as_array().is_some_and(|rows| rows.iter().all(referenced_necessity_label))
                    && recovery["events"].as_array().is_some_and(|rows| rows.iter().all(referenced_necessity_label));
        recovery["necessity_complete"] = json!(necessity_complete);
        // A vacuous or truncated retained set cannot establish turn-wide attribution.
        let attribution_complete = attempt_inventory_complete
                    && self.actual_attempts != 0
                    && recovery["attempts"].as_array().is_some_and(|rows| rows.iter().all(|row| {
                        row["retention_status"] == AttemptRetention::Complete.as_str() && row["model_time_attribution"]["complete"] == true
                    }));
        if attribution_complete && recovery["model_time_attribution_complete"] != false {
                    recovery["model_time_attribution_complete"] = json!(true);
                } else {
                    for key in ["model_time_attribution_complete", "model_time_components_complete"] {
                        if recovery[key] == true {
                            recovery[key] = json!(false);
                        }
                    }
                }
    }
}
