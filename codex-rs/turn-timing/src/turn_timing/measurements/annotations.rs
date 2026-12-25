//! Validate, resolve, admit and transfer caller-supplied measurement annotations.

mod dependency_labels;
mod recovery_labels;
mod request_labels;

use std::collections::BTreeSet;

use serde_json::Value;
use serde_json::json;

use super::Capture;
use super::LIMIT;
use super::super::NANOS_PER_MILLISECOND;
use super::super::labels::WorkKind;
use super::TurnTimingState;
use dependency_labels::dependency_labels;
use recovery_labels::recovery_labels;

fn lowercase_sha256(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Whether rework evidence names an implementation milestone at or before the bound.
fn implemented_by(revision: &Value, bound_ns: u128) -> bool {
    revision["implementedAtMs"].as_u64()
        .is_some_and(|at| u128::from(at) * NANOS_PER_MILLISECOND <= bound_ns)
}

impl Capture {
    /// Bind a deferred "next" annotation to the first dispatch of a later request.
    pub(super) fn transfer_next_annotation(&mut self, request: &str, dispatch_ns: u128) {
        if self.annotations.get("next").is_some_and(|row| row["afterRequestId"].as_str() != Some(request))
            && let Some(mut annotation) = self.annotations.remove("next") {
            if annotation["workKind"] != WorkKind::Rework.as_str()
                || implemented_by(&annotation["revision"], dispatch_ns)
            {
                annotation["samplingRequestId"] = json!(request);
                if let Some(fields) = annotation.as_object_mut() { fields.remove("afterRequestId"); }
                // Removing the pending storage key frees the slot before transfer.
                self.annotations.insert(request.to_owned(), annotation);
            } else {
                // This is the actual target, not a later retry or request.
                self.next_annotation_ordering_gaps = self.next_annotation_ordering_gaps.saturating_add(1);
            }
        }
    }

    fn validate_annotation_capacity(&self, packet: &Value) -> Result<(), String> {
        for (collection, id_field, retained, error) in [
            ("requests", "samplingRequestId", &self.annotations, "request annotation retention is full"),
            ("dependencyNodes", "id", &self.dependency_annotations, "dependency annotation retention is full"),
        ] {
            let added = packet[collection].as_array().into_iter().flatten()
                .filter_map(|row| row[id_field].as_str())
                .filter(|id| !retained.contains_key(*id))
                .collect::<BTreeSet<_>>()
                .len();
            if retained.len() + added > LIMIT {
                return Err(error.into());
            }
        }
        Ok(())
    }
}

impl TurnTimingState {
    /// Validate the optional annotations before the plan owner performs effects.
    pub fn validate_measurement_annotations(&self, packet: &Value) -> Result<Value, String> {
        if serde_json::to_vec(packet).map_err(|error| error.to_string())?.len() > 32 * 1024 {
            return Err("measurement annotations exceed 32 KiB".into());
        }
        let object = packet.as_object().ok_or("measurements must be an object")?;
        if object.keys().any(|key| !matches!(key.as_str(), "requests" | "recovery" | "dependencyNodes")) {
            return Err("measurements accepts only requests, recovery and dependencyNodes".into());
        }
        let state = self.state();
        let mut resolved = packet.clone();
        dependency_labels(packet, &state)?;
        self.request_labels(&state, &mut resolved)?;
        recovery_labels(&state, &resolved)?;
        state.measurements.validate_annotation_capacity(&resolved)?;
        Ok(resolved)
    }

    /// Recheck stateful admission under PlanStore's publication gate. Values
    /// such as "current" were already resolved on initial tool entry.
    pub fn validate_measurement_annotation_capacity(&self, packet: &Value) -> Result<(), String> {
        self.state().measurements.validate_annotation_capacity(packet)
    }

    pub fn record_measurement_annotations(&self, packet: Value) {
        let mut state = self.state();
        state.measurements.enabled = true;
        if state.measurements.validate_annotation_capacity(&packet).is_err() {
            // Publication can await I/O after validation. If a deferred slot
            // moved in the meantime, keep the old annotations and expose loss.
            state.measurements.annotation_admission_conflicts =
                state.measurements.annotation_admission_conflicts.saturating_add(1);
            return;
        }
        if let Some(rows) = packet.get("dependencyNodes").and_then(Value::as_array) {
            for row in rows {
                if let Some(id) = row["id"].as_str() {
                    state.measurements.dependency_annotations.insert(id.to_owned(), row.clone());
                }
            }
        }
        if let Some(rows) = packet.get("requests").and_then(Value::as_array) {
            for row in rows {
                if let Some(id) = row.get("samplingRequestId").and_then(Value::as_str) {
                    state.measurements.annotations.insert(id.to_owned(), row.clone());
                }
            }
        }
        if let Some(recovery) = packet.get("recovery") {
            state.measurements.recovery_evidence = Some(recovery.clone());
        }
    }
}

// These are caller assertions, including the referenced duplicate-work inputs.
// Prompt-context provenance and selector bookkeeping are not.
pub(super) const REQUEST_ANNOTATION_FIELDS: &[&str] = &[
    "workKind", "revision", "unnecessary", "necessityEvidenceRef", "operationId",
    "duplicateOf", "modelTimeAttribution", "effectiveInputSha256", "workspaceStateSha256",
    "configurationSha256", "duplicateEvidenceRef",
];
