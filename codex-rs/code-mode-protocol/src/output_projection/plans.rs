//! Owns the compact display of a plan receipt.

use codex_protocol::plan_tool::INVENTORY_ID_PREFIX;
use serde_json::Value;

use crate::output_projection::encoded_json_len;
use serde_json::Map;
use serde_json::json;

/// A compact plan receipt includes the identities needed for the next update.
/// No separate task-state prompt repeats the checklist. Scripts can read the
/// complete stored plan from the returned object.
pub(super) fn plan_receipt(raw: &Value) -> Option<Value> {
    let object = raw.as_object()?;
    // Only a successful plan response has this shape; errors print unchanged.
    object.get("current_plan")?;
    let projected = object
        .iter()
        .filter(|(key, _)| {
            matches!(
                key.as_str(),
                "message" | "effect" | "no_progress" | "revision" | "step_ids"
                    | "obligations" | "pending" | "completion_authority" | "lineage_complete" | "candidate_review" | "resolve_skipped"
                    | "pinned_requirements" | "remaining_requirements" | "inventory"
            )
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<serde_json::Map<_, _>>();
    let mut projected = projected;
    // Retain literal scope here. Only request assembly can prove the
    // original user input still precedes this result after compaction.
    if let Some(revisions) = raw.get("step_revisions").or_else(|| raw["lineage"].get("step_revisions")) {
        projected.insert("step_revisions".into(), revisions.clone());
    }
    if raw.get("tool_failure").is_none() {
        // Keep pending actions and their exact IDs. Omit optional bodies only
        // when the same receipt already carries them under the matching owner.
        if let Some(pending) = projected.get_mut("pending").and_then(Value::as_object_mut) {
            for (id, detail) in pending {
                let Some(fields) = detail.as_object_mut() else { continue };
                let inventory = id.strip_prefix(INVENTORY_ID_PREFIX)
                    .filter(|key| fields.get("source").and_then(Value::as_str) == Some(*key))
                    .and_then(|key| raw["inventory"].get(key));
                fields.retain(|key, value| {
                    let owner = match key.as_str() {
                        "requirement" => inventory.and_then(|row| row.get(key))
                            .or_else(|| raw["pinned_requirements"][id].get("text"))
                            .or_else(|| raw["remaining_requirements"].get(id)),
                        "validation_argv" | "worker_evidence" | "disposition" => {
                            inventory.and_then(|row| row.get(key))
                        }
                        _ => None,
                    };
                    owner != Some(&*value)
                });
            }
        }
        delegation_inventory(&mut projected);
    }
    Some(Value::Object(projected))
}

/// Factor only the exact plan-store sentence. Never merge disposition,
/// evidence, or status fields, and never shorten an unresolved ID.
pub(in crate::output_projection) fn delegation_inventory(projected: &mut Map<String, Value>) {
    const PREFIX: &str = "Reconcile delegation from call \"";
    const SUFFIX: &str = "\": the parent still owns unassigned work and any work left by failed, partial, or canceled attempts.";
    let Some(entries) = projected.get("inventory").and_then(Value::as_object) else {
        return;
    };
    if entries.len() < 2 || entries.contains_key("delegations") {
        return;
    }
    let mut calls = Map::new();
    for (id, entry) in entries {
        if id.strip_prefix("host-delegation-").is_some_and(|s| {
            s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
        }) && entry.as_object().is_some_and(|fields| fields.len() == 1)
            && let Some(call) = entry["requirement"].as_str()
                .and_then(|s| s.strip_prefix(PREFIX)?.strip_suffix(SUFFIX))
            && !call.is_empty()
            && call.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            calls.insert(id.clone(), Value::from(call));
        }
    }
    if calls.len() < 2 {
        return;
    }
    let others: Map<_, _> = entries.iter()
        .filter(|(id, _)| !calls.contains_key(*id))
        .map(|(id, entry)| (id.clone(), entry.clone()))
        .collect();
    let group = json!({
        "delegations": {
            "requirement_per_entry": format!("{PREFIX}{{call_id}}{SUFFIX}"),
            "inventory_id_to_call_id": calls,
        },
        "other_entries": others,
    });
    if encoded_json_len(&group) < encoded_json_len(entries) {
        projected.insert("inventory".into(), group);
    }
}
