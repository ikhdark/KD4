//! Resolves labels to retained model requests.

use std::collections::BTreeSet;

use serde_json::Value;
use serde_json::json;

use crate::turn_timing::labels::WorkKind;
use super::REQUEST_ANNOTATION_FIELDS;
use super::lowercase_sha256;
use super::super::NANOS_PER_MILLISECOND;
use super::super::TurnTimingState;
use super::super::text;

impl TurnTimingState {
    pub(super) fn request_labels(
        &self,
        state: &std::sync::MutexGuard<'_, crate::turn_timing::TurnTimingStateInner>,
        resolved: &mut Value,
    ) -> Result<(), String> {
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
        Ok(())
    }
}
