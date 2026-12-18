use codex_protocol::ToolName;
use serde_json::Value;
use std::collections::HashMap;

use super::pack_evidence_sequence;
use super::unique_indices;
use super::unique_match;

/// The multi-agent task read under any configured non-MCP namespace, under its
/// plain name (no namespace tools), or in its rendered nested-result name.
/// Code Mode's runtime display recipes (code-mode-runtime tool_result_to_v8)
/// see the real ToolName, so they cover the first two; the rendered
/// `<ns>__get_agent_task` form reaches this only from core's projection of
/// displayed nested results (ToolName::plain of the result's tool name).
/// MCP tools keep their own projection.
pub(super) fn is_get_agent_task(tool: &ToolName) -> bool {
    match tool.namespace.as_deref() {
        Some(namespace) => tool.name == "get_agent_task" && !namespace.starts_with("mcp__"),
        None => tool.name == "get_agent_task"
            || tool.name.strip_suffix("__get_agent_task")
                .is_some_and(|namespace| !namespace.is_empty() && !namespace.starts_with("mcp__")),
    }
}

/// Project the owner-issued completion summary against the full receipt
/// printed alongside it. Neither a bounded summary nor a reference upgrades
/// a worker's declaration to accepted proof.
pub(super) fn compact_submitted_receipt(tool: &ToolName, raw: &Value) -> Option<Value> {
    let name = tool.name.as_str();
    let submit_tool = match tool.namespace.as_deref() {
        Some(namespace) => !namespace.starts_with("mcp__") && name == "submit_agent_receipt",
        None => name == "submit_agent_receipt"
            || (!name.starts_with("mcp__") && name.ends_with("__submit_agent_receipt")),
    };
    if !submit_tool {
        return None;
    }
    let receipt = raw.get("receipt")?.as_object()?;
    let evidence = raw.get("completion_evidence")?.as_object()?;
    let identity = ["assignment_id", "attempt_id"];
    if !identity.iter().all(|key| receipt.get(*key).is_some_and(Value::is_string)
        && receipt.get(*key) == evidence.get(*key))
    {
        return None;
    }
    let mut display = evidence.clone();
    if !display.contains_key("identity_same_as_receipt") {
        // The enclosing full receipt supplies both fields. Version and seal
        // metadata are independent and still shown in the summary.
        display.shift_remove("assignment_id");
        display.shift_remove("attempt_id");
        display.insert("identity_same_as_receipt".into(), Value::Bool(true));
    }
    if let Some(changes) = receipt.get("declared_changes").and_then(Value::as_array)
        && let Some(paths) = display.get("changed_paths").and_then(Value::as_array)
        && !paths.is_empty()
        && paths.iter().all(Value::is_string)
        && !display.contains_key("changed_paths_from_declared_changes")
    {
        let by_path = unique_indices(changes.iter().enumerate().filter_map(|(index, change)| {
            change["path"].as_str().map(|path| (index, path))
        }));
        let indices: Option<Vec<_>> = paths.iter()
            .map(|path| by_path.get(path.as_str()?).copied().flatten())
            .collect();
        if let Some(indices) = indices
            && serde_json::to_string(&indices).ok()?.len().saturating_add(23)
                < serde_json::to_string(paths).ok()?.len()
        {
            display.shift_remove("changed_paths");
            display.insert("changed_paths_from_declared_changes".into(), serde_json::json!(indices));
        }
    }
    if let Some(results) = receipt.get("criterion_results").and_then(Value::as_array) {
        let by_id = unique_indices(results.iter().enumerate().filter_map(|(index, result)| {
            result["criterion_id"].as_str().map(|id| (index, id))
        }));
        compact_completion_proof_references(
            &mut display, results, &by_id, "criterion_source_inspection_references", "source_inspection",
        );
        compact_completion_proof_references(
            &mut display, results, &by_id, "criterion_execution_references", "execution",
        );
    }
    let display = Value::Object(display);
    let mut projected = raw.clone();
    if serde_json::to_string(&display).ok()?.len() < serde_json::to_string(evidence).ok()?.len() {
        projected["completion_evidence"] = display;
    }
    compact_receipt_call_ids(&mut projected);
    // Each owner table retains row order and all original columns. Keep the
    // literal row form for sparse results and small or dissimilar receipts.
    compact_receipt_row_table(&mut projected, "/receipt/declared_changes", "path");
    compact_receipt_row_table(&mut projected, "/receipt/criterion_results", "criterion_id");
    compact_receipt_row_table(&mut projected, "/receipt/handoff_source_manifest/entries", "path");
    compact_receipt_row_table(&mut projected, "/receipt/handoff_source_manifest/scopes", "path");
    (&projected != raw).then_some(projected)
}

fn compact_receipt_row_table(projected: &mut Value, pointer: &str, identity: &str) {
    let Some(field) = projected.pointer_mut(pointer) else {
        return;
    };
    let Some(rows) = field.as_array().filter(|rows| {
        (4..=256).contains(&rows.len())
            && rows.iter().all(|row| row.get(identity).is_some_and(Value::is_string))
    }) else {
        return;
    };
    if let Some(table) = pack_evidence_sequence(rows)
        && table.to_string().len() < field.to_string().len()
    {
        *field = table;
    }
}

fn compact_receipt_call_ids(projected: &mut Value) {
    let Some(receipt) = projected.get_mut("receipt").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(ids) = receipt.get("validation_call_ids").and_then(Value::as_array) else {
        return;
    };
    let Some(results) = receipt.get("criterion_results").and_then(Value::as_array) else {
        return;
    };
    let by_call = unique_indices(results.iter().enumerate().filter_map(|(index, result)| {
        result.pointer("/evidence_ref/call_id")?.as_str().map(|id| (index, id))
    }));
    let mut rows = ids.clone();
    for id in &mut rows {
        // A proof reference and a declared call have different roles. Encode
        // only the already-literal identity; never infer proof from membership.
        let Some(text) = id.as_str().filter(|text| text.len() >= 36) else {
            continue;
        };
        let Some(Some(index)) = by_call.get(text) else { continue; };
        let alias = serde_json::json!({"call_id_from_criterion_result": index});
        if alias.to_string().len() < id.to_string().len() {
            *id = alias;
        }
    }
    if &rows != ids {
        receipt.insert("validation_call_ids".into(), Value::Array(rows));
    }
}

fn compact_completion_proof_references(
    display: &mut serde_json::Map<String, Value>,
    results: &[Value],
    by_id: &HashMap<&str, Option<usize>>,
    array: &str,
    ref_key: &str,
) {
    let Some(references) = display.get_mut(array).and_then(Value::as_array_mut) else {
        return;
    };
    for reference in references.iter_mut().filter_map(Value::as_object_mut) {
        let (Some(id), Some(proof @ Value::Object(_))) =
            (reference.get("criterion_id").and_then(Value::as_str), reference.get(ref_key))
        else {
            continue;
        };
        // Match the whole typed proof, not just a reused identifier. If
        // an ID is repeated, distinguish exact duplicates from differing proofs.
        let index = match by_id.get(id) {
            Some(Some(index)) => (results[*index].get("evidence_ref") == Some(proof)).then_some(*index),
            Some(None) => unique_match(results.iter().enumerate().filter(|(_, result)| {
                result["criterion_id"].as_str() == Some(id) && result.get("evidence_ref") == Some(proof)
            })).map(|(index, _)| index),
            None => None,
        };
        if let Some(index) = index
            && !reference.contains_key("evidence_ref_from_criterion_result")
            && proof.to_string().len() > 64
        {
            reference.shift_remove(ref_key);
            reference.insert("evidence_ref_from_criterion_result".into(), Value::from(index));
        }
    }
}

/// Keep the first exact body inline and refer to it from later reports. No
/// report or occurrence is removed, and the native JavaScript result is unchanged.
pub(super) fn grouped_findings_without_repeated_evidence(tool: &ToolName, raw: &Value) -> Option<Value> {
    let tool_matches = match tool.namespace.as_deref() {
        Some("agents") => {
            matches!(tool.name.as_str(), "group_agent_findings" | "agent_task")
        }
        None => matches!(
            tool.name.as_str(),
            "group_agent_findings" | "agent_task" | "agents__agent_task" | "agents__group_agent_findings"
        ),
        _ => false,
    };
    if !tool_matches
        || raw["acceptance"] != "not_evaluated"
        || raw["discards_reports"] != false
        || !raw["groups"].is_array()
        || !raw["verification_candidates"].is_array()
    {
        return None;
    }
    let reports = raw["reports"].as_array()?;
    let mut first = std::collections::HashMap::new();
    let mut duplicates = Vec::new();
    for (index, report) in reports.iter().enumerate() {
        // Only the durable report shape qualifies. Do not rewrite another
        // operation's output or hide any separately selected source detail.
        if !report["assignment_id"].is_string()
            || !report["attempt_id"].is_string()
            || !report["version"].is_u64()
        {
            return None;
        }
        let evidence = report["result"]["evidence"].as_str()?;
        if evidence.len() < 512 {
            continue;
        }
        match first.entry(evidence) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                if report["result"].get("evidence_same_as").is_some() {
                    return None;
                }
                duplicates.push((index, *entry.get()));
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(index);
            }
        }
    }
    if duplicates.is_empty() {
        return None;
    }
    let mut duplicates = duplicates.into_iter().peekable();
    let projected_reports = reports.iter().enumerate().map(|(index, report)| {
        let Some(&(duplicate, first)) = duplicates.peek() else {
            return Some(report.clone());
        };
        if index != duplicate {
            return Some(report.clone());
        }
        duplicates.next();
        let projected = report.as_object()?.iter().map(|(key, value)| {
            let value = if key == "result" {
                let mut fields: serde_json::Map<_, _> = value.as_object()?.iter()
                    .filter(|(key, _)| key.as_str() != "evidence")
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                fields.insert("evidence_same_as".into(),
                    Value::String(format!("/reports/{first}/result/evidence")));
                Value::Object(fields)
            } else {
                value.clone()
            };
            Some((key.clone(), value))
        }).collect::<Option<_>>()?;
        Some(Value::Object(projected))
    }).collect::<Option<Vec<_>>>()?;
    let mut projected_reports = Some(Value::Array(projected_reports));
    let projected = raw.as_object()?.iter().map(|(key, value)| {
        let value = if key == "reports" { projected_reports.take()? } else { value.clone() };
        Some((key.clone(), value))
    }).collect::<Option<_>>()?;
    Some(Value::Object(projected))
}

/// A task read prints its assignment and that assignment's immutable capsule.
/// Print a capsule value once when it exactly equals its assignment field; an
/// amended or otherwise differing value stays in both. The capsule's identity,
/// handles, manifest and every other field remain, and scripts keep the raw string.
pub(super) fn task_without_repeated_capsule_values(raw: &Value) -> Option<Value> {
    const SHARED: [(&str, &str); 12] = [
        ("objective", "objective"),
        ("requirements", "acceptance_criteria"),
        ("read_scope", "read_scope"),
        ("write_scope", "write_scope"),
        ("stop_condition", "stop_condition"),
        ("dependencies", "dependencies"),
        ("risk_hints", "risk_hints"),
        ("contract_claims", "contract_claims"),
        ("relation", "relation"),
        ("integration_plan", "integration_plan"),
        ("prohibited_changes", "prohibited_changes"),
        ("required_evidence", "required_evidence"),
    ];
    let assignment = raw.get("task")?.get("assignment")?.as_object()?;
    let text = assignment.get("task_capsule")?.as_str()?;
    let Ok(Value::Object(mut capsule)) = serde_json::from_str::<Value>(text) else {
        return None;
    };
    // Only this assignment's own capsule; anything else prints unchanged.
    if capsule.get("assignment_id").is_none_or(|id| assignment.get("assignment_id") != Some(id)) {
        return None;
    }
    let mut same = serde_json::Map::new();
    for (field, outer) in SHARED {
        if capsule.contains_key(field) && capsule.get(field) == assignment.get(outer) {
            capsule.shift_remove(field);
            same.insert(field.into(), Value::from(outer));
        }
    }
    if same.is_empty() {
        return None;
    }
    let mut projected = raw.clone();
    // Display only: scripts, storage and /task/assignment recovery return the
    // capsule's JSON string, never this object's paths.
    projected["task"]["assignment"]["task_capsule"] = serde_json::json!({
        "display_only": "script value is the capsule JSON string",
        "sha256": hex::encode(<sha2::Sha256 as sha2::Digest>::digest(text.as_bytes())),
        "bytes": text.len(),
        "same_as_assignment": same,
        "remaining_fields": capsule,
    });
    (projected.to_string().len() < raw.to_string().len()).then_some(projected)
}
