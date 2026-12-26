//! Fits a read_file result into the model's delivery budget.

use std::sync::Arc;

use codex_tool_artifacts::select_file_snapshot_with_ceiling;
use codex_tool_artifacts::source::snapshot::file_recovery_recipe;
use codex_tool_artifacts::source::snapshot::file_selection_complete;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_MAX_SELECTORS;

use codex_tools::JsonToolOutput;

use super::packet::ReadPacket;
use super::selection::SourceRead;
use super::snapshot::RetainedSnapshot;
use super::snapshot::create_backed_snapshot;
use super::snapshot::snapshot_failure;
use super::snapshot::without_snapshot;

const SELECTOR_DIAGNOSTICS_BOUNDED: &str =
    "Selector diagnostics were bounded for exact delivery. omitted_candidates and *_omitted count undelivered details. Split the original selectors into batches to recover those diagnostics.";
const REFITTED_WITHOUT_SNAPSHOT: &str =
    "The selection was refitted without a retained snapshot. Use smaller read_file batches for the undelivered original selectors, preserving the path and read settings. Do not combine different source identities.";
const REFITTED_WITH_SNAPSHOT: &str =
    "The requested envelope exceeded delivery capacity. Exact selections were refitted; when no selector resolved, a source prefix is provided. This is not complete original-selector coverage. Pass recovery.arguments to read_tool_output when provided. A source prefix does not resolve a failed selector. Recover omitted diagnostics in batches of the original selectors against the same source identity.";
const PREVIEW_SHORTENED_WITH_SNAPSHOT: &str =
    "The preview was shortened to fit delivery. Pass recovery.arguments to read_tool_output for the remaining snapshot bytes.";
const PREVIEW_SHORTENED_WITHOUT_SNAPSHOT: &str =
    "The preview was shortened and snapshot recovery is unavailable. Use read_file with bounded bytes selectors for the missing range on the same source. Do not combine different source identities.";

pub(super) fn compact_file_diagnostics(value: &mut serde_json::Value, invocation: &ToolInvocation) {
    if let Some(errors) = value.get_mut("selector_errors").and_then(serde_json::Value::as_array_mut) {
        for error in errors {
            let candidates = error["candidates"].as_array().map_or(0, Vec::len);
            if let Some(count) = error["omitted_candidates"].as_u64() {
                error["omitted_candidates"] = json!(count + candidates as u64);
            }
            error["candidates"] = json!([]);
            if let Some(message) = error["message"].as_str() {
                let end = message.floor_char_boundary(message.len().min(160));
                let bounded = format!("{}{}", &message[..end], if end < message.len() { "…" } else { "" });
                error["message"] = json!(bounded);
            }
        }
    }
    value["delivery_note"] = json!(SELECTOR_DIAGNOSTICS_BOUNDED);
    if let Some(fields) = value.as_object_mut() {
        fields.remove("page_selectors");
    }
    let mut fits = file_projection_fits(value, invocation);
    for (field, count) in [("selector_bindings", "selector_bindings_omitted"), ("selector_errors", "selector_errors_omitted")] {
        while !fits {
            let Some(rows) = value.get_mut(field).and_then(serde_json::Value::as_array_mut) else {
                break;
            };
            let old_len = rows.len();
            if old_len == 0 {
                break;
            }
            rows.truncate(old_len / 2);
            value[count] = json!(value[count].as_u64().unwrap_or(0) + (old_len - old_len / 2) as u64);
            fits = file_projection_fits(value, invocation);
        }
    }
}

// Reuse the recovery engine's lexical boundaries only when explicitly requested.
// Ordinary source reads do not parse JSON or build a new index. Exact source bytes
// (including whitespace and key order) remain the snapshot identity.
pub(super) fn file_projection_fits(value: &serde_json::Value, invocation: &ToolInvocation) -> bool {
    let output = JsonToolOutput::with_success(value.clone(), None);
    crate::tools::context::ensure_exact_model_delivery(&output, invocation).is_ok()
}

/// Shortens the model's view of a packet until it fits its budget. A script
/// receives the packet itself, so its view is never shortened.
pub(super) async fn fit_projection(
    packet: &mut ReadPacket,
    source: &SourceRead,
    invocation: &ToolInvocation,
) -> Result<(), FunctionCallError> {
    let ReadPacket { projected, successful, .. } = packet;
    if !source.budget.script_consumer && !file_projection_fits(projected, invocation) {
        compact_file_diagnostics(projected, invocation);
        if projected["selector_errors_omitted"].as_u64().unwrap_or(0) > 0
            || projected["selector_bindings_omitted"].as_u64().unwrap_or(0) > 0
        {
            *successful = false;
            projected["complete"] = json!(false);
        }
        if !file_projection_fits(projected, invocation) {
            refit_selection(packet, source, invocation).await?;
        }
    }
    Ok(())
}

    /// Refit against the actual escaped envelope. Keep the one
    /// source snapshot; do not reread, reparse, or write it twice.
async fn refit_selection(
    packet: &mut ReadPacket,
    source: &SourceRead,
    invocation: &ToolInvocation,
) -> Result<(), FunctionCallError> {
    let ReadPacket { output, projected, successful, delivered_identity, refit_selectors, retained } = packet;
    let RetainedSnapshot { artifact, artifact_id, .. } = retained;
    let SourceRead { origin, budget, canonical, rendered_from, .. } = source;
    let explicit_selection = budget.explicit_selection;
    if !origin.from_fixture && artifact_id.is_none() && artifact.is_none() {
        let retained = create_backed_snapshot(invocation, canonical).await;
        *artifact_id = retained.complete.then(|| retained.artifact_id()).flatten();
        if artifact_id.is_none() {
            projected["snapshot_error"] = json!(snapshot_failure(&retained));
        }
    }
    *successful = false;
    projected["complete"] = json!(false);
    projected["delivered_selection_complete"] = json!(false);
    if let Some(fields) = projected.as_object_mut() {
        fields.remove("readback_sha256");
    }
    projected["artifact_id"] = json!(artifact_id);
    projected["retained_artifact_complete"] = json!(artifact_id.is_some());
    projected["retained_bytes"] = json!(if artifact_id.is_some() { canonical.exact_bytes } else { 0 });
    projected["delivery_note"] = if explicit_selection && artifact_id.is_none() {
        json!(REFITTED_WITHOUT_SNAPSHOT)
    } else if explicit_selection {
        json!(REFITTED_WITH_SNAPSHOT)
    } else if rendered_from.is_some() {
        // Refitting replaces the row carrying the HTML representation warning.
        output["results"][0]["message"].clone()
    } else if artifact_id.is_some() {
        json!(PREVIEW_SHORTENED_WITH_SNAPSHOT)
    } else {
        json!(PREVIEW_SHORTENED_WITHOUT_SNAPSHOT)
    };
    let mut ceiling = budget.selection_ceiling / 2;
    loop {
        let snapshot = Arc::clone(canonical);
        let selectors = refit_selectors.clone();
        let (mut prefix, next) = tokio::task::spawn_blocking(move || {
            select_file_snapshot_with_ceiling(&snapshot, selectors, ceiling)
        }).await.map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?
            .map_err(|error| FunctionCallError::RespondToModel(error.for_model()))?;
        if artifact_id.is_none() {
            without_snapshot(&mut prefix);
        }
        // A refit is incomplete for the original request and
        // may have omitted every successful selector.
        prefix.complete = false;
        projected["file_complete"] = json!(file_selection_complete(&prefix));
        projected["selection_status"] = json!(prefix.selection_outcome());
        projected["results"] = serde_json::to_value(&prefix).map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?["results"].take();
        if let Some(fields) = projected.as_object_mut() {
            fields.remove("continuation");
            fields.remove("recovery");
            fields.remove("page_selectors");
        }
        if let (Some(id), Some(next)) = (&*artifact_id, next) {
            projected["continuation"] = json!(next);
            projected["recovery"] = crate::tools::command_output_artifact::recovery_recipe(id, [next]);
        }
        if let Some(id) = &*artifact_id && let Some(recipe) = file_recovery_recipe(projected, id, READ_TOOL_OUTPUT_MAX_SELECTORS) {
            projected["recovery"] = recipe;
        }
        *delivered_identity = prefix.delivered_evidence();
        if file_projection_fits(projected, invocation) || ceiling == 0 {
            break;
        }
        ceiling /= 2;
    }
    Ok(())
}
