//! Validate, resolve and admit caller-supplied measurement annotations.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::Capture;
use super::LIMIT;
use super::NANOS_PER_MILLISECOND;
use super::TurnTimingState;
use super::text;
use super::RecoveryOutcome;
use crate::turn_timing::labels::{Necessity, WorkKind};

fn lowercase_sha256(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl Capture {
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
        if let Some(rows) = packet.get("dependencyNodes") {
            let rows = rows.as_array().filter(|rows| rows.len() <= 128)
                .ok_or("dependencyNodes must contain at most 128 annotations")?;
            let known = state.model_requests.iter().map(|request| crate::turn_timing::generation_id(request.generation_index))
                .chain(state.tool_calls.iter().map(|call| call.execution_id.0.clone())).collect::<BTreeSet<_>>();
            let mut seen = BTreeSet::new();
            for row in rows {
                let fields = row.as_object().ok_or("dependency node annotation must be an object")?;
                if fields.keys().any(|key| !matches!(key.as_str(), "id" | "repeatOf" | "workIdentity"
                    | "inputIdentity" | "necessity" | "necessityEvidence" | "evidenceRef")) {
                    return Err("unsupported dependency node annotation field".into());
                }
                let id = row["id"].as_str().filter(|id| known.contains(*id)).ok_or("dependency node is not retained in this turn")?;
                if !seen.insert(id) || !text(row.get("evidenceRef")) {
                    return Err("dependency labels require unique native IDs and evidenceRef".into());
                }
                for field in ["workIdentity", "inputIdentity"] {
                    if let Some(value) = row.get(field) {
                        let hash = value.as_str().unwrap_or_default();
                        if !lowercase_sha256(hash) {
                            return Err("dependency work/input identities must be lowercase SHA256".into());
                        }
                    }
                }
                if let Some(repeat) = row.get("repeatOf")
                    && (!repeat.as_str().is_some_and(|prior| prior != id && known.contains(prior))
                        || !row["workIdentity"].is_string() || !row["inputIdentity"].is_string())
                {
                    return Err("repeatOf requires a distinct retained native node and work/input identities".into());
                }
                if let Some(necessity) = row.get("necessity") {
                    let Some(necessity) = necessity.as_str().and_then(Necessity::from_wire) else {
                        return Err("necessity must be required, unnecessary or unknown".into());
                    };
                    if necessity != Necessity::Unknown && !row["necessityEvidence"].as_array().is_some_and(|refs|
                        !refs.is_empty() && refs.len() <= 16 && refs.iter().all(|value| text(Some(value)))) {
                        return Err("necessity assessments require 1..16 evidence references".into());
                    }
                }
            }
        }
        if let Some(rows) = resolved.get_mut("requests") {
            let rows = rows.as_array_mut().filter(|rows| rows.len() <= 128)
                .ok_or("measurements.requests must contain at most 128 annotations")?;
            let mut seen = BTreeSet::new();
            for row in rows {
                let fields = row.as_object().ok_or("request annotation must be an object")?;
                if fields.keys().any(|key| key != "samplingRequestId"
                    && !REQUEST_ANNOTATION_FIELDS.contains(&key.as_str()))
                {
                    return Err("unsupported request annotation field".into());
                }
                let id = row.get("samplingRequestId").and_then(Value::as_str).ok_or("samplingRequestId is required")?;
                let next = id == "next";
                let id = if id == "current" || next {
                    state.model_requests.last().and_then(|request| request.sampling_request_id.as_deref())
                } else { Some(id) }.ok_or("current sampling request is unavailable")?.to_owned();
                let request = state.model_requests.iter().find(|request| request.sampling_request_id.as_deref() == Some(&id))
                    .ok_or("measurement request is not retained in this turn")?;
                if !seen.insert(if next { "next".to_owned() } else { id.clone() }) {
                    return Err("duplicate measurement request identity".into());
                }
                let kind = row.get("workKind").map(|kind| {
                    kind.as_str().and_then(WorkKind::from_wire)
                        .ok_or("workKind must be implementation, rework or other")
                }).transpose()?;
                if kind == Some(WorkKind::Rework) {
                    let revision = row.get("revision").ok_or("rework requires revision evidence")?;
                    let hash = revision.get("artifactSha256").and_then(Value::as_str).unwrap_or_default();
                    let at = revision.get("implementedAtMs").and_then(Value::as_u64);
                    // A deferred annotation has no dispatch time yet. Require
                    // an already-observed milestone, then check the actual
                    // target's dispatch when consuming the "next" selector.
                    let upper_bound = if next {
                        state.elapsed_since_start(self.clock.sample().time.monotonic_ns)
                    } else {
                        request.dispatch_ns
                    };
                    if !lowercase_sha256(hash)
                        || !text(revision.get("evidenceRef")) || !at.zip(upper_bound)
                            .is_some_and(|(at, bound)| u128::from(at) * NANOS_PER_MILLISECOND <= bound) {
                        return Err(if next {
                            "rework for next requires an implemented artifact SHA256, referenced attribution and an already-observed implementation milestone"
                        } else {
                            "rework requires an implemented artifact SHA256, referenced attribution and a pre-dispatch implementation milestone"
                        }.into());
                    }
                }
                if let Some(unnecessary) = row.get("unnecessary")
                    && (!unnecessary.is_boolean() || !text(row.get("necessityEvidenceRef")))
                {
                    return Err("necessity labels require a boolean and necessityEvidenceRef".into());
                }
                if let Some(attribution) = row.get("modelTimeAttribution") {
                    let fields = attribution.as_object().ok_or("modelTimeAttribution must be an object")?;
                    if fields.get("requestSpan").is_some_and(|span| !span.is_object() && !span.is_null()) {
                        return Err("modelTimeAttribution.requestSpan must be an object or null".into());
                    }
                }
                row["samplingRequestId"] = json!(if next { "next" } else { &id });
                if next { row["afterRequestId"] = json!(id); }
            }
        }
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
