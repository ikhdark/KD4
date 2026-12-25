//! Owns the compact display of a submitted agent-task receipt.

use std::collections::HashMap;

use codex_protocol::ToolName;
use serde_json::Value;

use super::super::pack_evidence_sequence;
use super::super::unique_indices;
use super::super::unique_match;

/// Project the owner-issued completion summary against the full receipt
/// printed alongside it. Neither a bounded summary nor a reference upgrades
/// a worker's declaration to accepted proof.
pub(in crate::output_projection) fn compact_submitted_receipt(tool: &ToolName, raw: &Value) -> Option<Value> {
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
