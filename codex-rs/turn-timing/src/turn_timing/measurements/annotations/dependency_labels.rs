//! Validates labels on dependency graph nodes.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::turn_timing::labels::Necessity;
use super::lowercase_sha256;
use super::super::text;

pub(super) fn dependency_labels(
    packet: &Value,
    state: &std::sync::MutexGuard<'_, crate::turn_timing::TurnTimingStateInner>,
) -> Result<(), String> {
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
    Ok(())
}
