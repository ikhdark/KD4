//! Validates labels on recovery events.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::turn_timing::labels::Necessity;
use super::super::RecoveryOutcome;
use super::super::text;

pub(super) fn recovery_labels(
    state: &std::sync::MutexGuard<'_, crate::turn_timing::TurnTimingStateInner>,
    resolved: &Value,
) -> Result<(), String> {
    if let Some(recovery) = resolved.get("recovery") {
        if !recovery.is_object() { return Err("measurements.recovery must be an object".into()); }
        if recovery.get("necessity_complete").is_some_and(|value| !value.is_boolean()) {
            return Err("recovery.necessity_complete must be a boolean".into());
        }
        if let Some(events) = recovery.get("events") {
            let events = events.as_array().filter(|events| events.len() <= 128)
                .ok_or("recovery.events must contain at most 128 labels")?;
            if events.iter().any(|event| !text(event.get("event_id"))) {
                return Err("recovery event labels require an event_id".into());
            }
            let mut known = state.measurements.attempts.values()
                .filter(|attempt| attempt["recovery_induced"] == true)
                .filter_map(|attempt| attempt["recovery_event_id"].as_str().map(str::to_owned))
                .collect::<BTreeSet<_>>();
            let decisions = state.retry_decisions.measurement_snapshot(
                state.started_sample.map(|sample| sample.time.monotonic_ns));
            if let Some(decisions) = decisions["rows"].as_array() {
                for decision in decisions {
                    let bound = decision["executed_physical_attempt_id"].as_str()
                        .is_some_and(|id| known.contains(&format!("retry:{id}")));
                    if !bound { known.insert(format!("retry-decision:{}", decision["decision_id"])); }
                }
            }
            let mut unique = BTreeSet::new();
            for event in events {
                let id = event["event_id"].as_str().unwrap_or_default();
                if !known.contains(id) || !unique.insert(id) {
                    return Err("recovery labels require unique retained native event IDs".into());
                }
                if event.get("unnecessary").is_some_and(|label| !label.is_boolean())
                    || ((event.get("unnecessary").is_some()
                        || event.get("necessity").is_some_and(|label| !label.is_null() && label != Necessity::Unknown.as_str()))
                        && !text(event.get("necessity_evidence_ref")))
                {
                    return Err("recovery necessity labels require a boolean unnecessary assessment when supplied and necessity_evidence_ref".into());
                }
                if event["outcome"].as_str().and_then(RecoveryOutcome::from_wire) == Some(RecoveryOutcome::ProgressRestored)
                    && !text(event.get("progress_evidence_ref")) {
                    return Err("restored progress requires progress_evidence_ref".into());
                }
            }
        }
    }
    Ok(())
}
