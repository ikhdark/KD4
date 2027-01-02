//! Owns the compact display of a plan result.

use std::collections::HashSet;

use codex_protocol::plan_tool::DELEGATION_ID_PREFIX;
use codex_protocol::plan_tool::INVENTORY_ID_PREFIX;
use codex_protocol::plan_tool::PlanUpdateEffect;
use codex_protocol::plan_tool::delegated_call;
use codex_protocol::plan_tool::delegation_requirement;
use serde::Deserialize;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::output_projection::encoded_json_len;

/// What KD4 says on its own. A script that expects only its plan back may not print it.
const NOTES: &[&str] = &["later_messages", "verification_gap"];

/// The notes that a plan result carries.
pub fn plan_notes(raw: &Value) -> Map<String, Value> {
    NOTES.iter().filter_map(|key| Some(((*key).to_owned(), raw.get(*key)?.clone()))).collect()
}

/// What the next update needs: the revision, what this one changed and what is still open.
/// The caller sent the checklist or read it before, so only scripts get it back.
pub(super) fn plan_receipt(raw: &Value) -> Option<Value> {
    let object = raw.as_object()?;
    // Only a successful plan response has this shape; errors print unchanged.
    object.get("current_plan")?;
    let effect = PlanUpdateEffect::deserialize(object.get("effect")?).ok()?;
    let shown: &[&str] = if effect.keeps_steps() {
        &["effect", "revision", "changed", "step_states", "unresolved", "pending"]
    } else {
        &["effect", "revision", "step_ids", "step_states", "unresolved", "remaining_requirements", "pending"]
    };
    let mut printed = shown.iter()
        .filter_map(|key| Some(((*key).to_owned(), object.get(*key)?.clone())))
        .chain(plan_notes(raw))
        .collect::<Map<_, _>>();
    if let Some(mut obligations) = object.get("obligations").and_then(Value::as_object).cloned() {
        // The open IDs stand in unresolved, and a count of zero says nothing.
        obligations.retain(|key, value| key != "unresolved" && *value != json!(0));
        if !obligations.is_empty() {
            printed.insert("obligations".into(), Value::Object(obligations));
        }
    }
    if !effect.keeps_steps()
        && let Some(rows) = object.get("inventory").and_then(Value::as_object)
    {
        let open = object.get("unresolved").and_then(Value::as_array).into_iter().flatten()
            .filter_map(|id| id.as_str()?.strip_prefix(INVENTORY_ID_PREFIX))
            .collect::<HashSet<_>>();
        let rows = rows.iter()
            .filter(|(id, _)| open.contains(id.as_str()))
            .map(|(id, row)| (id.clone(), row.clone()))
            .collect::<Map<_, _>>();
        if !rows.is_empty() {
            printed.insert("inventory".into(), Value::Object(rows));
        }
    }
    without_repeated_texts(&mut printed);
    delegation_inventory(&mut printed);
    Some(Value::Object(printed))
}

/// Keep pending actions and their exact IDs. Omit a text only when this display
/// already carries it under the same ID.
fn without_repeated_texts(printed: &mut Map<String, Value>) {
    let Some(Value::Object(mut pending)) = printed.remove("pending") else { return };
    for (id, detail) in &mut pending {
        let Some(fields) = detail.as_object_mut() else { continue };
        let inventory = id.strip_prefix(INVENTORY_ID_PREFIX)
            .filter(|key| fields.get("source").and_then(Value::as_str) == Some(*key))
            .and_then(|key| printed.get("inventory")?.get(key));
        fields.retain(|key, value| {
            let owner = match key.as_str() {
                "requirement" => inventory.and_then(|row| row.get(key))
                    .or_else(|| printed.get("remaining_requirements")?.get(id)),
                "disposition" => inventory.and_then(|row| row.get(key)),
                _ => None,
            };
            owner != Some(&*value)
        });
    }
    printed.insert("pending".into(), Value::Object(pending));
}

/// Say once what all open delegation rows ask for. Never merge disposition,
/// evidence, or status fields, and never shorten an unresolved ID.
fn delegation_inventory(printed: &mut Map<String, Value>) {
    let Some(entries) = printed.get("inventory").and_then(Value::as_object) else {
        return;
    };
    if entries.len() < 2 || entries.contains_key("delegations") {
        return;
    }
    let mut calls = Map::new();
    for (id, entry) in entries {
        if id.starts_with(DELEGATION_ID_PREFIX)
            && entry.as_object().is_some_and(|fields| fields.len() == 1)
            && let Some(call) = entry["requirement"].as_str().and_then(delegated_call)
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
            "requirement_per_entry": delegation_requirement("{call_id}"),
            "inventory_id_to_call_id": calls,
        },
        "other_entries": others,
    });
    if encoded_json_len(&group) < encoded_json_len(entries) {
        printed.insert("inventory".into(), group);
    }
}
