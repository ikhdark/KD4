//! Choosing which display projection applies to a tool result.

use codex_protocol::ToolName;
use serde_json::Value;
use std::collections::HashMap;
use std::hash::Hash;

mod agent_tasks;
mod commands;
mod evidence_sequence;
mod failure_history;
mod listings;
mod patches;
mod plans;
mod reads;
mod routine;
mod structured;
mod tool_names;

pub use commands::available_capture;
pub use commands::routine_launch_receipt;
use routine::RoutineSuccess;
pub use evidence_sequence::EVIDENCE_SEQUENCE_COLUMNS;
pub use evidence_sequence::EVIDENCE_SEQUENCE_MAX_ROWS;
pub use evidence_sequence::EVIDENCE_SEQUENCE_VALUES;
pub use evidence_sequence::pack_evidence_sequence;
pub use failure_history::model_visible_error_text;
pub use patches::PATCH_VERIFICATION_FAILED;
pub use failure_history::omit_first_attempt_history;
pub use failure_history::omit_first_failure_history;
pub use tool_names::is_command_launch_name;
pub use tool_names::is_command_name;
pub use tool_names::is_read_name;
pub use tool_names::is_workspace_read_name;
use failure_history::compact_failed_action_echoes;
use failure_history::failure_without_effects;
use failure_history::first_attempt_history_is_redundant;
use listings::compact_listing_cutoffs;
use listings::compact_listing_entries;
use listings::is_listing;
use listings::is_listing_tool;
use plans::plan_receipt;
use tool_names::is_command_tool;
use tool_names::is_read_tool;

const JSON_MIRROR_OMITTED: &str = "[Exact JSON mirror omitted; see structuredContent.]";

/// Display-only envelope projection, never for execution or storage.
/// Only known tool envelopes qualify; arbitrary user JSON must not be rewritten.
pub fn model_visible_tool_result(tool: &ToolName, raw: &Value) -> Option<Value> {
    if tool.namespace.is_none() && tool.name == "update_plan" {
        return plan_receipt(raw);
    }
    if tool.namespace.is_none() && tool.name == "apply_patch" {
        return patches::patch_without_repeated_summary(raw);
    }
    if tool.namespace.is_none()
        && matches!(
            tool.name.as_str(),
            "mcp_resources"
                | "list_mcp_resources"
                | "read_mcp_resource"
        )
        && let Some(preview) = raw.get("mcp_resource_preview").and_then(Value::as_object)
    {
        // The native owner already bounded this preview and removed encoded
        // bodies. Preserve bridge-supplied recovery without copying raw rows.
        let mut preview = preview.clone();
        for key in ["canonical_recovery", "operation_history"] {
            if let Some(value) = raw.get(key) {
                preview.insert(key.into(), value.clone());
            }
        }
        omit_first_attempt_history(&mut preview);
        return Some(Value::Object(preview));
    }
    if let Some(projected) = agent_tasks::grouped_findings_without_repeated_evidence(tool, raw) {
        return Some(projected);
    }
    // The task capsule projection composes with the generic rules below; a
    // result it does not apply to keeps exactly the generic projection.
    let task_read = agent_tasks::is_get_agent_task(tool);
    let capsule = task_read
        .then(|| agent_tasks::task_without_repeated_capsule_values(raw))
        .flatten();
    let command = is_command_tool(tool);
    let read = is_read_tool(tool);
    let local_text_tool = command || read;
    if !local_text_tool && tool.namespace.is_none() && !tool.name.starts_with("mcp__") {
        // Plain-named task reads get the same first-attempt history rule as
        // namespaced ones; other plain tools stay unprojected.
        let mut projected = capsule.or_else(|| {
            // Do not introduce a new recipe for arbitrary flattened tool names.
            (task_read && first_attempt_history_is_redundant(raw.as_object()?))
                .then(|| raw.clone())
        })?;
        if let Some(object) = projected.as_object_mut() {
            omit_first_attempt_history(object);
        }
        return Some(projected);
    }
    let raw = capsule.as_ref().unwrap_or(raw);
    let object = raw.as_object()?;
    // Registration is what lets a whole printed result show its source or
    // command text raw; an envelope with nothing to compact still needs it.
    let raw_text = local_text_tool
        && (object.get("output").is_some_and(Value::is_string)
            || object
                .get("results")
                .and_then(Value::as_array)
                .is_some_and(|results| {
                    results.iter().any(|result| {
                        result.get("text").is_some_and(Value::is_string)
                            || (result["selector"]["kind"] == "search"
                                && result["value"]["hydrated_ranges"].as_array().is_some_and(
                                    |ranges| {
                                        ranges.iter().any(|range| {
                                            range.get("text").is_some_and(Value::is_string)
                                        })
                                    },
                                ))
                    })
                }));
    let mcp_text = !local_text_tool
        && object
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|content| {
                content.iter().any(|item| {
                    item["type"] == "text" && item.get("text").is_some_and(Value::is_string)
                })
            });
    let command_streams = command
        && (object.get("streams_complete") == Some(&Value::Bool(true))
            || object.get("stream_chunks_complete") == Some(&Value::Bool(true)))
        && object.get("stdout").is_some_and(Value::is_string)
        && object.get("stderr").is_some_and(Value::is_string);
    let mcp_content = (!local_text_tool)
        .then(|| object.get("structuredContent").filter(|value| !value.is_null())
            .zip(object.get("content").and_then(Value::as_array)))
        .flatten();
    // Do not clone bodies that the display recipe will immediately discard.
    // Native results and script-visible streams keep their original values.
    let mut projected = object.iter()
        .filter(|(key, _)| !(command_streams && matches!(key.as_str(), "stdout" | "stderr" | "streams_complete"))
            && !(mcp_content.is_some() && key.as_str() == "content"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<serde_json::Map<_, _>>();
    if let Some((structured, content)) = mcp_content {
        let retained = content.iter().filter_map(|item| {
            let mirror = item["type"] == "text"
                && item["text"].as_str().is_some_and(|text| {
                    codex_protocol::mcp::is_structured_content_mirror(text, structured)
                });
            if !mirror { return Some(item.clone()); }
            if item.as_object().is_some_and(|item| item.len() == 2) { return None; }
            // Annotations, position and provider metadata are independent
            // evidence, even when the body is an exact structured JSON mirror.
            let mut reference = item.as_object()?.iter()
                .filter(|(key, _)| key.as_str() != "text")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<serde_json::Map<_, _>>();
            reference.insert("text".into(), Value::String(
                JSON_MIRROR_OMITTED.to_string(),
            ));
            Some(Value::Object(reference))
        }).collect();
        projected.insert("content".into(), Value::Array(retained));
    }
    if command {
        commands::project_command(tool, object, &mut projected);
    } else if read {
        reads::project_read(tool, raw, object, &mut projected);
    }
    omit_first_attempt_history(&mut projected);
    if local_text_tool {
        omit_first_failure_history(&mut projected);
    }
    (raw_text || mcp_text || capsule.is_some() || projected != *object)
        .then_some(Value::Object(projected))
}

/// Whether `printed_tool_result` may rewrite an object this tool returned. The
/// runtime asks before it registers a lazy display, so name a tool here when
/// it gains a projection.
pub fn has_display_projection(tool: &ToolName) -> bool {
    tool.namespace.is_some() || tool.name.starts_with("mcp__")
        || is_read_name(&tool.name) || is_command_name(&tool.name)
        || matches!(tool.name.as_str(), "update_plan" | "apply_patch" | "inspect_files" | "list_files"
            | "get_agent_task" | "submit_agent_receipt" | "mcp_resources" | "list_mcp_resources"
            | "read_mcp_resource")
}

/// Code Mode printing may use references that are not native schema fields.
/// Keep the native result and direct response's selector-binding contract intact.
pub fn printed_tool_result(tool: &ToolName, raw: &Value) -> Option<Value> {
    if let Some(projected) = agent_tasks::compact_submitted_receipt(tool, raw) {
        return Some(projected);
    }
    let routine = RoutineSuccess::of(tool, raw);
    let committed_patch = matches!(routine, Some(RoutineSuccess::Patch));
    let complete_read = reads::is_complete_read(tool, raw);
    let (listing, cutoffs) = if is_listing(tool, raw) {
        (compact_listing_entries(raw), compact_listing_cutoffs(raw))
    } else {
        (None, None)
    };
    let mut projected = model_visible_tool_result(tool, raw)
        .or_else(|| (routine.is_some() || complete_read || listing.is_some() || cutoffs.is_some())
            .then(|| raw.clone()))?;
    if tool.namespace.is_none() && tool.name == "read_file" {
        reads::compact_selector_bindings(raw, &mut projected);
    }
    if let (Some(routine), Some(object)) = (routine, projected.as_object_mut()) {
        routine.compact(raw, object);
    }
    if tool.namespace.is_none() && tool.name == "apply_patch" {
        patches::reference_printed_patch_conflict_duplicates(raw, &mut projected);
        patches::compact_refused_patch(raw, &mut projected);
        if committed_patch
            && let Some(printed) = projected.as_object_mut()
        {
            patches::change_columns(printed);
        }
    }
    if is_command_tool(tool)
        && let Some(object) = projected.as_object_mut()
    {
        compact_failed_action_echoes(raw, object);
        commands::pipe_origin(raw, object);
    }
    if let Some(table) = cutoffs {
        projected["unexplored"] = table;
    }
    if let Some(table) = listing
        && let Some(object) = projected.as_object_mut()
    {
        object.insert("entries".into(), table);
    }
    if is_read_tool(tool)
        && let Some(object) = projected.as_object_mut()
    {
        reads::compact_printed_read(tool, raw, complete_read, object);
    }
    if is_command_tool(tool)
        && commands::exited_without_handle(raw)
        && raw["exit_code"] == 0
        && raw["error"].is_null()
        && raw["tool_failure"].is_null()
        && let Some(object) = projected.as_object_mut()
    {
        commands::compact_command_recovery(raw, object);
    }
    Some(projected)
}

fn exact_byte_selector_key(selector: &Value) -> Option<(u64, u64)> {
    let selector = selector.as_object()?;
    if selector.len() != 3 || selector.get("kind")?.as_str()? != "bytes" {
        return None;
    }
    Some((selector.get("start")?.as_u64()?, selector.get("end")?.as_u64()?))
}

fn unique_indices<K: Eq + Hash>(
    keys: impl Iterator<Item = (usize, K)>,
) -> HashMap<K, Option<usize>> {
    let mut by_key = HashMap::new();
    for (index, key) in keys {
        by_key.entry(key).and_modify(|slot| *slot = None).or_insert(Some(index));
    }
    by_key
}

fn unique_match<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

/// Count the exact compact encoding without allocating a serialized body.
fn encoded_json_len(value: &impl serde::Serialize) -> usize {
    codex_protocol::artifact::script_pages::serialized_len(value).unwrap_or(usize::MAX)
}
