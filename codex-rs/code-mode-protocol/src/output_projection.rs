use codex_protocol::ToolName;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_protocol::tool_failure::ToolFailureCode;
use serde_json::Value;
use std::collections::HashMap;
use std::hash::Hash;

mod agent_tasks;
mod commands;
mod patches;
mod reads;
mod receipts;
mod routine;
mod structured;

pub use commands::available_capture;
pub use commands::routine_launch_receipt;
use routine::RoutineSuccess;

/// The two display encodings used by Code Mode's packEvidenceSequence.
/// Callers choose whether to send this projection and account for its framing.
pub fn pack_evidence_sequence(values: &[Value]) -> Option<Value> {
    if !(4..=8192).contains(&values.len()) {
        return None;
    }
    if values.iter().all(Value::is_number) {
        let mut ranges: Vec<[u64; 2]> = Vec::new();
        for value in values {
            let id = value.as_u64()?;
            if id > crate::MAX_JS_SAFE_INTEGER {
                return None;
            }
            if let Some(last) = ranges.last_mut() {
                if id <= last[1] {
                    return None;
                }
                if id == last[1] + 1 {
                    last[1] = id;
                    continue;
                }
            }
            ranges.push([id, id]);
        }
        return Some(serde_json::json!({"ranges": ranges}));
    }
    if values.len() > 512 {
        return None;
    }
    let columns: Vec<_> = values.first()?.as_object()?.keys().collect();
    if !(2..=32).contains(&columns.len()) {
        return None;
    }
    let rows = values.iter().map(|row| {
        let row = row.as_object()?;
        if row.len() != columns.len() {
            return None;
        }
        columns.iter().map(|key| row.get(*key)).collect::<Option<Vec<_>>>()
    }).collect::<Option<Vec<_>>>()?;
    Some(serde_json::json!({"columns":columns,"rows":rows}))
}

/// Bare native names only. Callers must verify namespace and ownership first.
pub fn is_read_name(name: &str) -> bool {
    matches!(name, "read_file" | "read_tool_output")
}

/// Bare native names only. Callers must verify namespace and ownership first.
pub fn is_command_launch_name(name: &str) -> bool {
    matches!(name, "exec_command" | "cargo_workspace")
}

/// Include subsequent polls, not just the initial launch.
pub fn is_command_name(name: &str) -> bool {
    is_command_launch_name(name) || name == "write_stdin"
}

fn is_read_tool(tool: &ToolName) -> bool {
    tool.namespace.is_none() && is_read_name(&tool.name)
}

fn is_command_tool(tool: &ToolName) -> bool {
    tool.namespace.is_none() && is_command_name(&tool.name)
}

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
                "[Exact JSON mirror omitted; see structuredContent.]".to_string(),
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

/// Apply the same display-only retry-memory rule to an uncaught native error.
/// The bridge's Error message/property and original tool receipt stay intact.
pub fn model_visible_error_text(text: &str) -> Option<String> {
    let (line, tail) = text.split_once('\n').map_or((text, None), |(line, tail)| (line, Some(tail)));
    let mut envelope: Value = serde_json::from_str(line.strip_prefix("Error: ")?).ok()?;
    let object = envelope.as_object_mut()?;
    if object.len() != 1 {
        return None;
    }
    serde_json::from_value::<codex_protocol::tool_failure::ToolFailure>(
        object.get("tool_failure")?.clone(),
    ).ok()?;
    if !omit_first_failure_history(object) {
        return None;
    }
    let mut projected = format!("Error: {envelope}");
    if let Some(tail) = tail {
        projected.push('\n');
        projected.push_str(tail);
    }
    Some(projected)
}

/// Reuse the display rule on an already-decoded, owned native failure envelope.
pub fn omit_first_failure_history(projected: &mut serde_json::Map<String, Value>) -> bool {
    let Some(failure) = projected.get_mut("tool_failure") else { return false };
    let repeated_reason = omit_repeated_powershell_reason(failure);
    // Selector summaries link to the full diagnostic; they do not duplicate it.
    let history = failure.get_mut("details").and_then(Value::as_object_mut)
        .is_some_and(omit_first_attempt_history);
    history || repeated_reason
}

// Accept only string tags, not serde's alternate object encoding for enums.
fn status_is<'a, T: serde::Deserialize<'a> + PartialEq>(value: &'a Value, expected: T) -> bool {
    value.is_string() && T::deserialize(value).is_ok_and(|actual| actual == expected)
}

fn failure_without_effects(raw: &Value) -> bool {
    let failure = &raw["tool_failure"];
    status_is(&failure["execution_state"], ToolExecutionState::NotStarted)
        && status_is(&failure["effects"], ToolEffectsState::None)
}

fn omit_repeated_powershell_reason(failure: &mut Value) -> bool {
    if !status_is(&failure["code"], ToolFailureCode::InvalidSyntax)
        || failure["details"]["handler_refusal"] != "powershell_syntax"
    {
        return false;
    }
    let Some(message) = failure["message"].as_str() else { return false };
    let Some((reason, metadata)) = message.rsplit_once("\nTool error metadata: ") else { return false };
    let (metadata, suffix) = metadata.split_once('\n').unwrap_or((metadata, ""));
    let Ok(Value::Object(metadata)) = serde_json::from_str(metadata) else { return false };
    if metadata.len() != 2 || metadata["kind"] != "powershell_syntax"
        || !metadata["summary"].as_str().is_some_and(|summary| {
            !summary.is_empty()
                && reason.split_once("\nReason: ").is_some_and(|(_, detail)| {
                    detail == summary || detail.strip_prefix(summary)
                        .is_some_and(|rest| rest.starts_with("\nUse: "))
                })
        })
    {
        return false;
    }
    failure["message"] = Value::String(if suffix.is_empty() {
        reason.to_owned()
    } else {
        format!("{reason}\n{suffix}")
    });
    true
}

/// Retry memory exists to surface earlier outcomes for identical input. A
/// first attempt has none, so its advisory repeats only this call's identity
/// and fixed policy text. Scripts and harness fingerprints keep the native field.
pub fn omit_first_attempt_history(projected: &mut serde_json::Map<String, Value>) -> bool {
    first_attempt_history_is_redundant(projected)
        && projected.shift_remove("operation_history").is_some()
}

fn first_attempt_history_is_redundant(object: &serde_json::Map<String, Value>) -> bool {
    let Some(history) = object.get("operation_history").and_then(Value::as_object) else {
        return false;
    };
    let exact_keys = |value: &Value, keys: &[&str]| {
        value.as_object().is_some_and(|object| {
            object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))
        })
    };
    // Accept only the host's known first-attempt advisory shape. Preserve the
    // entire value if a producer adds, renames or specializes a recovery fact.
    // The current journal records the recovery reason and enqueue outcome.
    // Never hide missing durability, an active recovery or an unfamiliar policy.
    let Some(policy) = history.get("retry_policy").and_then(Value::as_str) else {
        return false;
    };
    match history.len() {
        11 if policy == "memory_is_not_authorization_or_a_permanent_retry_ban; unchanged_uncertain_attempts_require_owner_recovery_first; changed_state_or_settled_no_effects_transient_failures_allow_reconsideration" => {}
        13 if history.get("recovery_reason").is_some_and(Value::is_null)
            && history.get("persistence").and_then(Value::as_str) == Some(crate::ToolHistoryPersistence::Queued.as_str())
            && policy == "memory_is_not_authorization_or_a_permanent_retry_ban; unresolved_effects_require_owner_recovery_regardless_of_observed_state; settled_no_effects_transient_failures_allow_reconsideration" => {}
        _ => return false,
    }
    let (Some(instance), Some(origin)) = (
        history.get("instance"),
        history.get("parameters_and_original_result"),
    ) else { return false };
    exact_keys(instance, &[
        "thread_id", "turn_id", "call_id", "source", "strategy", "operation",
        "input_revision", "backend", "effective_input_known", "configuration_revision",
        "observed_state_revision", "outcome", "failure_code", "fingerprint",
    ])
        && exact_keys(origin, &["thread_id", "turn_id", "call_id"])
        && ["thread_id", "turn_id", "call_id"].into_iter().all(|key| origin[key] == instance[key])
        && history.get("version").and_then(Value::as_u64) == Some(1)
        && history.get("grouping").and_then(Value::as_str) == Some("typed_failure_context_not_proven_shared_cause")
        && history.get("state_coverage").and_then(Value::as_str) == Some("observed_revisions_only_external_changes_unknown")
        && history.get("previous_attempt_count").and_then(Value::as_u64) == Some(0)
        && history.get("previous_unsuccessful_attempt_count").and_then(Value::as_u64) == Some(0)
        && history.get("unchanged_unsuccessful_attempt_count").and_then(Value::as_u64) == Some(0)
        && history.get("last_unsuccessful_attempt").is_some_and(Value::is_null)
        && history.get("recovery_required").and_then(Value::as_bool) == Some(false)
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
            receipts::change_columns(printed);
        }
    }
    if is_command_tool(tool)
        && let Some(object) = projected.as_object_mut()
    {
        compact_failed_action_echoes(raw, object);
        receipts::pipe_origin(raw, object);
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

fn is_listing_tool(tool: &ToolName) -> bool {
    // The native inspect_files list operation and its standalone compatibility
    // tool both have plain registered names. An MCP tool can reuse either name.
    tool.namespace.is_none() && matches!(tool.name.as_str(), "list_files" | "inspect_files")
}

/// A whole listing has room for a column header; a partial listing has the
/// same entry format, but still needs all its original coverage diagnostics.
fn is_listing(tool: &ToolName, raw: &Value) -> bool {
    is_listing_tool(tool)
        && raw["effective_walk_options"].is_object()
        && raw["path"].is_string()
        && raw["entries"].is_array()
}

/// A depth-limited listing often repeats identical recovery instructions
/// for every sibling. Retain each path and all differing stop metadata.
fn compact_listing_cutoffs(raw: &Value) -> Option<Value> {
    let stops = raw["unexplored"].as_array()?;
    let mut table = pack_evidence_sequence(stops)?;
    let shared = take_shared_listing_columns(&mut table, &["path"])?;
    table["shared"] = shared;
    listing_table(&raw["unexplored"], table, "script: unexplored is an array of {path, reason, ...}")
}

fn compact_listing_entries(raw: &Value) -> Option<Value> {
    let entries = raw["entries"].as_array()?;
    if !(8..=512).contains(&entries.len()) {
        return None;
    }
    // Use the exact spelling in the response. Never normalize case or slash
    // spelling; a path we cannot reconstruct byte for byte stays unchanged.
    let root = raw["path"].as_str().unwrap_or_default();
    let base = (!root.is_empty()
        && entries.iter().all(|entry| {
            entry["path"]
                .as_str()
                .and_then(|path| path.strip_prefix(root))
                .is_some_and(|suffix| {
                    suffix.starts_with(['/', '\\'])
                        || (!suffix.is_empty() && root.ends_with(['/', '\\']))
                })
        }))
    .then_some(root);
    let mut table = pack_evidence_sequence(entries)?;
    let columns = table["columns"].as_array()?;
    let path_col = columns.iter().position(|col| col == "path")?;
    let metadata_col = columns.iter().position(|col| col == "metadata");
    let rows = table["rows"].as_array_mut()?;
    let metadata = metadata_col
        .map(|col| rows.iter().map(|row| row[col].clone()).collect::<Vec<_>>())
        .and_then(|values| pack_evidence_sequence(&values))
        .and_then(|mut table| {
            let shared = take_shared_listing_columns(&mut table, &[]);
            let columns = table["columns"].as_array()?.clone();
            let rows = table["rows"].as_array()?.clone();
            Some((columns, rows, shared))
        });
    for (index, row) in rows.iter_mut().enumerate() {
        if let Some(suffix) = base.and_then(|base| row[path_col].as_str()?.strip_prefix(base)) {
            row[path_col] = Value::from(suffix);
        }
        if let (Some(col), Some((_, metadata_rows, _))) = (metadata_col, &metadata) {
            row[col] = metadata_rows[index].clone();
        }
    }
    if let Some(base) = base {
        table["path_prefix"] = Value::from(base);
    }
    if let Some((columns, _, shared)) = metadata {
        table["metadata_columns"] = Value::Array(columns);
        if let Some(shared) = shared {
            table["metadata_shared"] = shared;
        }
    }
    if let Some(shared) = take_shared_listing_columns(&mut table, &["path", "metadata"]) {
        table["shared"] = shared;
    }
    listing_table(&raw["entries"], table, "script: entries is an array of {path, kind, ...}")
}

// Label the display before the rows: stored results still expose the original
// array, not the table. Include the label in the existing size comparison.
fn listing_table(raw: &Value, mut table: Value, shape: &str) -> Option<Value> {
    let mut printed = serde_json::json!({"display_only": shape});
    printed.as_object_mut()?.append(table.as_object_mut()?);
    (printed.to_string().len() < raw.to_string().len()).then_some(printed)
}

/// Put common field values in the header; remaining cells still follow the
/// column order. Only called with arrays emitted by pack_evidence_sequence.
fn take_shared_listing_columns(table: &mut Value, keep: &[&str]) -> Option<Value> {
    let columns = table["columns"].as_array()?;
    let rows = table["rows"].as_array()?;
    let first = rows.first()?.as_array()?;
    let common = columns
        .iter()
        .enumerate()
        .filter_map(|(index, name)| {
            let name = name.as_str()?;
            let value = first.get(index)?;
            (!keep.contains(&name) && rows.iter().all(|row| row.get(index) == Some(value)))
                .then(|| (index, name.to_owned(), value.clone()))
        })
        .collect::<Vec<_>>();
    if common.is_empty() {
        return None;
    }
    let columns = table["columns"].as_array_mut()?;
    for (index, _, _) in common.iter().rev() {
        columns.remove(*index);
    }
    for row in table["rows"].as_array_mut()? {
        let cells = row.as_array_mut()?;
        for (index, _, _) in common.iter().rev() {
            cells.remove(*index);
        }
    }
    Some(Value::Object(common.into_iter().map(|(_, key, value)| (key, value)).collect()))
}

fn compact_failed_action_echoes(raw: &Value, printed: &mut serde_json::Map<String, Value>) {
    if !failure_without_effects(raw) {
        return;
    }
    let actions = raw["tool_failure"]["safe_next_actions"].as_array();
    if let Some(actions) = actions
        && printed.get("tool_failure").and_then(|failure| failure["safe_next_actions"].as_array()) == Some(actions)
        && let Some(errors) = printed
            .get_mut("tool_failure")
            .and_then(|failure| failure.get_mut("field_errors"))
            .and_then(Value::as_array_mut)
    {
        for error in errors.iter_mut().filter_map(Value::as_object_mut) {
            let Some(correction) = error.get("correction").and_then(Value::as_str) else {
                continue;
            };
            if let Some(index) = actions.iter().position(|action| action.as_str() == Some(correction)) {
                let reference = Value::from(format!("tool_failure.safe_next_actions[{index}]"));
                if correction.len() > reference.to_string().len() + 8 {
                    error.shift_remove("correction");
                    error.insert("correction_same_as".into(), reference);
                }
            }
        }
    }
}

/// Count the exact compact encoding without allocating a serialized body.
fn encoded_json_len(value: &impl serde::Serialize) -> usize {
    #[derive(Default)]
    struct Counter(usize);

    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut counter = Counter::default();
    serde_json::to_writer(&mut counter, value).map_or(usize::MAX, |()| counter.0)
}

/// A compact plan receipt includes the identities needed for the next update.
/// No separate task-state prompt repeats the checklist. Scripts can read the
/// complete stored plan from the returned object.
fn plan_receipt(raw: &Value) -> Option<Value> {
    let object = raw.as_object()?;
    // Only a successful plan response has this shape; errors print unchanged.
    object.get("current_plan")?;
    let projected = object
        .iter()
        .filter(|(key, _)| {
            matches!(
                key.as_str(),
                "message" | "effect" | "no_progress" | "revision" | "step_ids"
                    | "obligations" | "pending" | "completion_authority" | "lineage_complete"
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
                let inventory = id.strip_prefix("inventory:")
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
        receipts::delegation_inventory(&mut projected);
    }
    Some(Value::Object(projected))
}
