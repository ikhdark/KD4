//! Owns rebuilding a full status map from a base plus a delta publication.

use std::collections::BTreeMap;

use codex_agent_task_store::AgentPartialResult;

use super::GET_TOOL;
use super::super::*;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum FindingStatus {
    Pass,
    Fail,
    Unknown,
}

type StatusMap = BTreeMap<String, FindingStatus>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusDelta {
    base: u32,
    set: StatusMap,
    remove: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct ReconstructedStatuses {
    base_version: u32,
    version: u32,
    statuses: StatusMap,
}

fn valid_status_id(id: &str) -> bool {
    matches!(id.as_bytes(), [b'F', b'0'..=b'9', b'0'..=b'9'])
}

fn valid_status_ids(statuses: &StatusMap) -> bool {
    statuses.keys().all(|id| valid_status_id(id))
}

pub(super) fn may_contain_status_publication(result: &AgentPartialResult) -> bool {
    result.version == 2
        && serde_json::from_str::<JsonValue>(&result.result.evidence)
            .ok()
            .and_then(|wire| {
                wire.as_object().map(|fields| {
                    (fields.contains_key("base")
                        && fields.contains_key("set")
                        && fields.contains_key("remove"))
                        || fields.keys().all(|id| valid_status_id(id))
                })
            })
            .unwrap_or(false)
}

pub(super) fn reconstruct_statuses(
    base: &AgentPartialResult,
    next: &AgentPartialResult,
) -> Result<ReconstructedStatuses, &'static str> {
    if base.assignment_id != next.assignment_id
        || base.attempt_id != next.attempt_id
        || base.version != 1
        || next.version != 2
    {
        return Err("expected exact versions 1 and 2 of the same attempt");
    }
    const INVALID_BASE: &str = "invalid base snapshot";
    const INVALID_DELTA: &str = "invalid status delta";
    const INVALID_FULL: &str = "invalid full snapshot";
    let mut statuses: StatusMap =
        serde_json::from_str(&base.result.evidence).map_err(|_| INVALID_BASE)?;
    if !valid_status_ids(&statuses) {
        return Err(INVALID_BASE);
    }
    let wire: JsonValue =
        serde_json::from_str(&next.result.evidence).map_err(|_| "invalid status publication")?;
    if wire.get("base").is_some() {
        let delta: StatusDelta =
            serde_json::from_value(wire).map_err(|_| INVALID_DELTA)?;
        let removals: BTreeSet<_> = delta.remove.iter().collect();
        if delta.base != base.version
            || !valid_status_ids(&delta.set)
            || removals.len() != delta.remove.len()
            || removals
                .iter()
                .any(|id| !statuses.contains_key(*id) || delta.set.contains_key(*id))
        {
            return Err(INVALID_DELTA);
        }
        for id in &delta.remove {
            statuses.remove(id);
        }
        statuses.extend(delta.set);
    } else {
        statuses = serde_json::from_value(wire).map_err(|_| INVALID_FULL)?;
        if !valid_status_ids(&statuses) {
            return Err(INVALID_FULL);
        }
    }
    Ok(ReconstructedStatuses {
        base_version: base.version,
        version: next.version,
        statuses,
    })
}

pub(super) fn status_recovery_error(message: &str) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!("{GET_TOOL}: provisional status recovery: {message}"))
}
