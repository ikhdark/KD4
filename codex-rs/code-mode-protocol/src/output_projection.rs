use codex_protocol::ToolName;
use serde_json::Value;
use std::collections::HashMap;
use std::hash::Hash;

mod receipts;

/// The two display encodings used by Code Mode's packEvidenceSequence.
/// Callers choose whether to send this projection and account for its framing.
pub fn pack_evidence_sequence(values: &[Value]) -> Option<Value> {
    if !(4..=8192).contains(&values.len()) {
        return None;
    }
    if values.iter().all(Value::is_number) {
        const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
        let mut ranges: Vec<[u64; 2]> = Vec::new();
        for value in values {
            let id = value.as_u64()?;
            if id > MAX_SAFE_INTEGER {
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

/// Display-only envelope projection, never for execution or storage.
/// Only known tool envelopes qualify; arbitrary user JSON must not be rewritten.
pub fn model_visible_tool_result(tool: &ToolName, raw: &Value) -> Option<Value> {
    if tool.namespace.is_none() && tool.name == "update_plan" {
        return plan_receipt(raw);
    }
    if tool.namespace.is_none() && tool.name == "apply_patch" {
        return patch_without_repeated_summary(raw);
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
    if let Some(projected) = grouped_findings_without_repeated_evidence(tool, raw) {
        return Some(projected);
    }
    // The task capsule projection composes with the generic rules below; a
    // result it does not apply to keeps exactly the generic projection.
    let task_read = is_get_agent_task(tool);
    let capsule = task_read
        .then(|| task_without_repeated_capsule_values(raw))
        .flatten();
    let local_text_tool = tool.namespace.is_none()
        && matches!(
            tool.name.as_str(),
            "read_file" | "read_tool_output" | "exec_command" | "write_stdin"
        );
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
    let command_streams = tool.namespace.is_none()
        && matches!(tool.name.as_str(), "exec_command" | "write_stdin")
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
    if tool.namespace.is_none() && matches!(tool.name.as_str(), "exec_command" | "write_stdin") {
        // Chunk IDs identify transport frames, not resumable commands or artifacts.
        projected.shift_remove("chunk_id");
        for key in [
            "raw_output_artifact_error",
            "raw_output_artifact_retention_limit_reason",
            "output_decoding_notice",
        ] {
            if projected.get(key) == Some(&Value::Null) {
                projected.shift_remove(key);
            }
        }
        if projected.get("raw_output_artifact_retention_limit_hit") == Some(&Value::Bool(false)) {
            projected.shift_remove("raw_output_artifact_retention_limit_hit");
        }
        // Omit only facts implied by an explicit, matching control field.
        // Contradictions and unknown lifecycle states must remain diagnosable.
        if object.get("execution_state").and_then(Value::as_str) == Some("exited")
            && object.get("process_exited") == Some(&Value::Bool(true))
        {
            projected.shift_remove("process_exited");
        }
        if object.get("output_complete") == Some(&Value::Bool(true))
            && object.get("output_reduced") == Some(&Value::Bool(false))
        {
            projected.shift_remove("output_reduced");
            // Every retained byte is already in view, so the locator recovers
            // nothing; direct responses likewise name it only when reduced.
            // Scripts keep both fields, and history pins carry their own.
            projected.shift_remove("raw_output_artifact_id");
            projected.shift_remove("raw_output_artifact_bytes");
            // The same holds for its reference once the exited command's whole,
            // completely captured log is this view. Polls and partial captures keep it.
            if object.get("execution_state").and_then(Value::as_str) == Some("exited")
                && object.get("session_id").is_none_or(Value::is_null)
                && object.get("streams_complete") == Some(&Value::Bool(true))
                && object.get("output_reference").is_some_and(|reference| {
                    reference["capture_complete"] == true && reference["missing_bytes"] == 0
                })
            {
                projected.shift_remove("output_reference");
            }
        }
        // Routine launch provenance repeats per call and often outweighs the
        // command output. Print what ran; anything unusual keeps the receipt.
        if let Some(receipt) = object
            .get("environment_receipt")
            .and_then(routine_launch_receipt)
        {
            projected.insert("environment_receipt".into(), receipt);
        }
        // These are exact script inputs, not a second copy to spend the cell's
        // display budget on. Scripts can explicitly emit selected stream data.
        // Compatibility booleans remain script-visible. Presentation names the
        // scope rather than conflating this poll with the cumulative transcript.
        if let Some(reduced) = object.get("output_reduced").and_then(Value::as_bool) {
            projected.insert(
                "current_chunk_display_complete".into(),
                Value::Bool(!reduced),
            );
            projected.shift_remove("output_reduced");
        }
        if let Some(complete) = object.get("streams_complete").and_then(Value::as_bool) {
            projected.insert("cumulative_streams_complete".into(), Value::Bool(complete));
            projected.shift_remove("streams_complete");
        }
        // A producer that emits this field also knows capture finalization and
        // exact aggregation, which these envelope fields cannot show. Print the
        // value a script reads; derive it only for envelopes that lack it.
        if object
            .get("raw_output_artifact_id")
            .is_some_and(Value::is_string)
            && !object
                .get("retained_artifact_complete")
                .is_some_and(Value::is_boolean)
        {
            let complete = object.get("process_exited") == Some(&Value::Bool(true))
                && object.get("session_id").is_none_or(Value::is_null)
                && object
                    .get("raw_output_artifact_error")
                    .is_none_or(Value::is_null)
                && object.get("raw_output_artifact_retention_limit_hit")
                    == Some(&Value::Bool(false));
            projected.insert("retained_artifact_complete".into(), Value::Bool(complete));
        }
        projected.shift_remove("output_complete");
        // SGR color is presentation, not command evidence. Keep the original
        // receipt and its exact recovery route whenever this display differs.
        // In particular, an incomplete or still-writing artifact cannot back
        // a lossy preview, so leave those results untouched.
        if tool.name == "exec_command"
            && object.get("retained_artifact_complete") == Some(&Value::Bool(true))
            && object["output_reference"]["capture_complete"] == true
            && object["output_reference"]["missing_bytes"] == 0
            && let Some(id) = object.get("raw_output_artifact_id").filter(|value| value.is_string())
            && let Some(output) = object.get("output").and_then(Value::as_str)
            && let Some(normalized) = strip_command_sgr(output)
        {
            projected.insert("output".into(), Value::String(normalized));
            projected.insert("output_display_normalized".into(), Value::String("ansi_sgr_only".into()));
            projected.insert("raw_output_artifact_id".into(), id.clone());
            if let Some(bytes) = object.get("raw_output_artifact_bytes") {
                projected.insert("raw_output_artifact_bytes".into(), bytes.clone());
            }
            if let Some(reference) = object.get("output_reference") {
                projected.insert("output_reference".into(), reference.clone());
            }
        }
    } else if tool.namespace.is_none()
        && matches!(tool.name.as_str(), "read_file" | "read_tool_output")
    {
        if object.get("source_sha256").is_some_and(Value::is_string)
            && object.get("canonical_sha256") == object.get("source_sha256")
        {
            projected.shift_remove("canonical_sha256");
        }
        if tool.name == "read_file"
            && object.get("complete").is_some_and(Value::is_boolean)
            && object.get("delivered_selection_complete") == object.get("complete")
        {
            projected.shift_remove("delivered_selection_complete");
        }
        if object.get("artifact_id") == Some(&Value::Null) {
            projected.shift_remove("artifact_id");
        }
        // Explicit live-file byte recipes remain available to scripts. Don't
        // print both those and an exact immutable binary recovery route.
        if tool.name == "read_file"
            && raw["read_mode"] == "unsupported_text"
            && raw["classification"]["kind"] == "likely_binary"
            && raw["retained_artifact_complete"] == true
            && raw["artifact_id"].is_string()
            && raw["file_bytes"].as_u64().is_some_and(|size| {
                raw["retained_bytes"].as_u64() == Some(size)
                    && raw["canonical_bytes"].as_u64() == Some(size)
            })
        {
            projected.shift_remove("binary_recovery");
        }
        // Native results retain source identity for history and scripts.
        // Presentation need not repeat an exactly reconstructible file URI.
        if let (Some(path), Some(uri)) = (
            object.get("path").and_then(Value::as_str),
            object.get("canonical_uri").and_then(Value::as_str),
        ) {
            let path = path.replace('\\', "/");
            let expected = if path.starts_with('/') {
                Some(format!("file://{path}"))
            } else if path.as_bytes().get(1) == Some(&b':')
                && path.as_bytes().get(2) == Some(&b'/')
                && path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            {
                Some(format!("file:///{path}"))
            } else {
                None
            };
            if expected.as_deref() == Some(uri) {
                projected.shift_remove("canonical_uri");
            }
        }
        if object.get("complete") == Some(&Value::Bool(true))
            && object.get("selection_status").and_then(Value::as_str) == Some("complete")
        {
            projected.shift_remove("selection_status");
        }
        // Inline-only reads have no recovery handle. Keep failure diagnostics,
        // partial retention and every live artifact's controls explicit.
        if tool.name == "read_file"
            && object.get("read_mode").and_then(Value::as_str) != Some("byte_ranges")
            && object.get("artifact_id").is_none_or(Value::is_null)
            && object.get("retained_bytes").and_then(Value::as_u64) == Some(0)
            && object.get("retained_artifact_complete") == Some(&Value::Bool(false))
            && object.get("snapshot_error").is_none_or(Value::is_null)
        {
            projected.shift_remove("retained_bytes");
            projected.shift_remove("retained_artifact_complete");
        }
        // Keep required retention and search fields even when reconstructible:
        // direct tool responses must still satisfy their advertised schema.
        if let Some(results) = projected.get_mut("results").and_then(Value::as_array_mut) {
            for result in results {
                let Some(result) = result.as_object_mut() else {
                    continue;
                };
                project_search_metadata(result);
                if let (Some(start), Some(end), Some(bytes)) = (
                    result
                        .get("canonical_range")
                        .and_then(|range| range["start"].as_u64()),
                    result
                        .get("canonical_range")
                        .and_then(|range| range["end"].as_u64()),
                    result.get("exact_bytes").and_then(Value::as_u64),
                ) && end.checked_sub(start) == Some(bytes)
                {
                    result.shift_remove("exact_bytes");
                }
                // A completed drain no longer needs a traversal plan. Keep its
                // diagnostic message, selector and exact range for provenance.
                if result.get("status").and_then(Value::as_str) == Some("ok")
                    && result.get("complete") == Some(&Value::Bool(true))
                    && !result.contains_key("continuation")
                {
                    result.shift_remove("subdivision_plan");
                }
            }
        }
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

fn omit_repeated_powershell_reason(failure: &mut Value) -> bool {
    if failure["code"] != "invalid_syntax"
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
            && history.get("persistence").and_then(Value::as_str) == Some("queued")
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

/// Keep each instrumented root's created executable and prepared shell startup.
/// Unobserved, dropped or unresolved launches, unresolved search roots and
/// observed descendants keep the complete receipt; the script value is unchanged.
fn routine_launch_receipt(receipt: &Value) -> Option<Value> {
    let receipt = receipt.as_object()?;
    if !receipt.get("unobserved_launch_environment")?.is_null()
        || receipt.get("dropped_details")?.as_u64()? != 0
        || !receipt.get("descendant_starts").is_none_or(Value::is_null)
    {
        return None;
    }
    let roots = receipt.get("roots")?.as_array()?;
    if roots.is_empty() {
        return None;
    }
    let mut compact = Vec::with_capacity(roots.len());
    for root in roots {
        if !root.get("descendant_cleanup_observation").is_none_or(Value::is_null) {
            // Native job evidence is not routine launch metadata. Keep the
            // full receipt with its root identity and independent reap result.
            return None;
        }
        let executable = root.get("resolved_executable")?.as_str()?;
        let environment = root.get("environment")?.as_object()?;
        if !root.pointer("/executable_identity/underlying_program")?.is_null()
            || environment
                .get("search_roots")
                .and_then(Value::as_array)
                .is_some_and(|roots| roots.iter().any(|root| !root["error"].is_null()))
        {
            return None;
        }
        let mut entry = serde_json::Map::from_iter([(
            "resolved_executable".to_string(),
            Value::from(executable),
        )]);
        if let Some(shell) = environment.get("shell").filter(|shell| !shell.is_null()) {
            entry.insert("shell".into(), shell.clone());
        }
        compact.push(Value::Object(entry));
    }
    Some(serde_json::json!({
        "roots": compact,
        "compact": "routine launch fields omitted; the result object keeps the full receipt",
    }))
}

/// Code Mode printing may use references that are not native schema fields.
/// Keep the native result and direct response's selector-binding contract intact.
pub fn printed_tool_result(tool: &ToolName, raw: &Value) -> Option<Value> {
    if let Some(projected) = compact_submitted_receipt(tool, raw) {
        return Some(projected);
    }
    let routine = RoutineSuccess::of(tool, raw);
    let committed_patch = matches!(routine, Some(RoutineSuccess::Patch));
    let complete_read = is_complete_read(tool, raw);
    let (listing, cutoffs) = if is_listing(tool, raw) {
        (compact_listing_entries(raw), compact_listing_cutoffs(raw))
    } else {
        (None, None)
    };
    let mut projected = model_visible_tool_result(tool, raw)
        .or_else(|| (routine.is_some() || complete_read || listing.is_some() || cutoffs.is_some())
            .then(|| raw.clone()))?;
    if tool.namespace.is_none() && tool.name == "read_file" {
        compact_selector_bindings(raw, &mut projected);
    }
    if let (Some(routine), Some(object)) = (routine, projected.as_object_mut()) {
        routine.compact(raw, object);
    }
    if tool.namespace.is_none() && tool.name == "apply_patch" {
        reference_printed_patch_conflict_duplicates(raw, &mut projected);
        compact_refused_patch(raw, &mut projected);
        compact_committed_patch_digests(raw, &mut projected);
        if committed_patch
            && let Some(printed) = projected.as_object_mut()
        {
            receipts::change_columns(printed);
        }
    }
    if tool.namespace.is_none()
        && matches!(tool.name.as_str(), "exec_command" | "write_stdin")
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
    if tool.namespace.is_none()
        && matches!(tool.name.as_str(), "read_file" | "read_tool_output")
        && let Some(object) = projected.as_object_mut()
    {
        if complete_read {
            compact_complete_read(raw, object);
        }
        compact_printed_search_matches(object);
        if complete_read && tool.name == "read_file" {
            compact_original_readback_digest(object);
            receipts::line_coverage(raw, object);
        }
        // Print exact aliases once, without changing native/direct receipts.
        // Only omit an alias when its matching primary field remains visible.
        if raw["retained_artifact_complete"] == true
            && object.get("canonical_bytes").is_some_and(Value::is_u64)
            && object.get("retained_bytes") == object.get("canonical_bytes")
        {
            object.shift_remove("retained_bytes");
        }
        if object.get("complete").is_some_and(Value::is_boolean)
            && object.get("delivered_selection_complete") == object.get("complete")
        {
            object.shift_remove("delivered_selection_complete");
        }
        if tool.name == "read_file"
            && let Some(recovery) = object.get_mut("recovery").and_then(Value::as_object_mut)
            && recovery.get("remaining_selectors").is_some_and(Value::is_array)
            && recovery.get("remaining_selectors") == recovery.get("arguments").and_then(|args| args.get("selectors"))
        {
            recovery.insert("remaining_selectors".into(), serde_json::json!({
                "same_as": "recovery.arguments.selectors"
            }));
        }
    }
    if tool.namespace.is_none()
        && matches!(tool.name.as_str(), "exec_command" | "write_stdin")
        && raw["execution_state"] == "exited"
        && raw["exit_code"] == 0
        && raw["session_id"].is_null()
        && raw["error"].is_null()
        && raw["tool_failure"].is_null()
        && let Some(object) = projected.as_object_mut()
    {
        // The standalone selector duplicates only the first part of the
        // callable recovery recipe, which may cover several omitted ranges.
        if let (Some(selector), Some(recovery)) =
            (object.get("recovery_selector").filter(|value| value.is_object()), object.get("recovery"))
            && command_recovery_selectors(recovery).and_then(|selectors| selectors.first())
                == Some(selector)
        {
            object.shift_remove("recovery_selector");
        }
        compact_command_artifact_aliases(object);
        compact_command_log_aliases(raw, object);
    }
    Some(projected)
}

fn compact_selector_bindings(raw: &Value, projected: &mut Value) {
    let Some(results) = raw.get("results").and_then(Value::as_array) else {
        return;
    };
    let Some(bindings) = projected.get_mut("selector_bindings").and_then(Value::as_array_mut) else {
        return;
    };
    // Native symbol/enclosing bindings resolve to exact byte selectors.
    // Index all such results (even incomplete ones) so duplicates remain
    // ambiguous. Keep exact matching for any other selector representation.
    let by_range = unique_indices(results.iter().enumerate().filter_map(|(index, result)| {
        exact_byte_selector_key(result.get("selector")?).map(|key| (index, key))
    }));
    // The native tool sorts, merges and normalizes reads; bind by the echoed
    // selector, never the request order. Refuse ambiguous or incomplete
    // matches, even if one of the duplicated results is itself complete.
    for binding in bindings.iter_mut().filter_map(Value::as_object_mut) {
        if binding.contains_key("result_index")
            || binding.get("syntax_error").is_some_and(|value| value != false)
            || !binding.get("selector_index").is_some_and(Value::is_u64)
        {
            continue;
        }
        let Some([selector]) = binding.get("resolved_selectors").and_then(Value::as_array).map(Vec::as_slice) else {
            continue;
        };
        // A one-result whole snapshot can omit its exact byte selector.
        // Keep the binding literal rather than referring to an omitted field.
        if raw["file_complete"] == true
            && results.len() == 1
            && selector["kind"] == "bytes"
            && selector["start"] == 0
            && selector.get("end") == raw.get("canonical_bytes")
        {
            continue;
        }
        let index = if let Some(key) = exact_byte_selector_key(selector) {
            by_range.get(&key).copied().flatten()
        } else {
            unique_match(results.iter().enumerate()
                .filter(|(_, result)| result.get("selector") == Some(selector)))
                .map(|(index, _)| index)
        };
        let Some(index) = index else { continue; };
        let result = &results[index];
        if result["status"] != "ok" || result["complete"] != true
            || !(result.get("text").is_some_and(Value::is_string)
                || result.get("data_base64").is_some_and(Value::is_string))
        {
            continue;
        }
        binding.shift_remove("resolved_selectors");
        binding.insert("result_index".into(), Value::from(index));
    }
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
    (table.to_string().len() < raw["unexplored"].to_string().len()).then_some(table)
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
    (table.to_string().len() < raw["entries"].to_string().len()).then_some(table)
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

fn command_recovery_selectors(recovery: &Value) -> Option<&[Value]> {
    if recovery["tool"] != "read_tool_output"
        || recovery.pointer("/arguments/artifact_id").and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return None;
    }
    let selectors = recovery.pointer("/arguments/selectors")?.as_array()?;
    (!selectors.is_empty() && selectors.iter().all(|selector| match selector["kind"].as_str() {
        Some("bytes") => matches!(exact_byte_selector_key(selector), Some((start, end)) if start < end),
        Some("lines") => matches!(
            (selector["start"].as_u64(), selector["end"].as_u64()),
            (Some(start), Some(end)) if start > 0 && start <= end
        ),
        _ => false,
    })).then_some(selectors.as_slice())
}

/// Whole-command display can share an exact copy of the drained log and
/// duplicate recovery calls. Scripts keep the separate streams and receipts.
fn compact_command_log_aliases(raw: &Value, printed: &mut serde_json::Map<String, Value>) {
    if raw["output_drained"] == true
        && raw["retained_output_complete"] == true
        && raw["output_reduced"] != true
        && printed.get("output").and_then(Value::as_str).is_some()
        && printed.get("retained_output") == printed.get("output")
    {
        printed.shift_remove("retained_output");
    }
    let repeated_recovery = printed.get("recovery").is_some_and(|recovery| {
        command_recovery_selectors(recovery).is_some()
            && printed.get("output_reference").is_some_and(|reference| {
                reference["capture_complete"] == true
                    && reference["retrieval_availability"] == "available"
                    && reference["missing_bytes"] == 0
                    && reference.get("recovery") == Some(recovery)
            })
    });
    if repeated_recovery
        && let Some(reference) = printed.get_mut("output_reference").and_then(Value::as_object_mut)
    {
        reference.shift_remove("recovery");
    }
}

/// No-op refusals can repeat the complete before image for each unapplied
/// file. Keep the retry plan, status, independent state and diagnostics.
fn compact_refused_patch(raw: &Value, printed: &mut Value) {
    if raw["success"] != false
        || raw["changes_exact"] != true
        || raw["tool_failure"]["execution_state"] != "not_started"
        || raw["tool_failure"]["effects"] != "none"
    {
        return;
    }
    if let Some(manifest) = printed.get_mut("manifest").and_then(Value::as_array_mut) {
        for row in manifest.iter_mut().filter_map(Value::as_object_mut) {
            if row.get("before").is_some_and(|before| {
                // The usual digest-bearing image is worth replacing; a bare
                // absent/unknown state can cost less than the reference.
                before.is_object() && before.to_string().len() >= 24
            })
                && row.get("before") == row.get("after")
                && !row.contains_key("after_same_as_before")
            {
                row.shift_remove("after");
                row.insert("after_same_as_before".into(), Value::Bool(true));
            }
            if let Some(hunk) = row.get("hunk_ordinal").filter(|hunk| hunk.is_u64())
                && row.get("hunk_ordinals").and_then(Value::as_array)
                    .is_some_and(|hunks| hunks.as_slice() == std::slice::from_ref(hunk))
            {
                row.shift_remove("hunk_ordinals");
            }
            if let Some(operation) = row.get("operation").filter(|operation| operation.is_string())
                && row.get("operations").and_then(Value::as_array)
                    .is_some_and(|operations| operations.as_slice() == std::slice::from_ref(operation))
            {
                row.shift_remove("operations");
            }
        }
    }
    if let Some(diagnostics) = printed.get_mut("diagnostics").and_then(Value::as_array_mut) {
        for note in diagnostics {
            compact_unreported_patch_review(note);
        }
    }
    if let Some(object) = printed.as_object_mut() {
        compact_failed_action_echoes(raw, object);
    }
}

fn compact_committed_patch_digests(raw: &Value, projected: &mut Value) {
    if raw["success"] != true || raw["outcome"] != "committed" || raw["changes_exact"] != true {
        return;
    }
    let Some(changes) = projected.get("changes").and_then(Value::as_array) else {
        return;
    };
    let mut changes_by_digest = std::collections::HashMap::new();
    for (index, change) in changes.iter().enumerate() {
        if let Some(sha) = change.pointer("/write_receipt/sha256").and_then(Value::as_str)
            .filter(|sha| sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            changes_by_digest.entry(sha.to_owned()).and_modify(|owner| *owner = None).or_insert(Some(index));
        }
    }
    let Some(diagnostics) = projected.get_mut("diagnostics").and_then(Value::as_array_mut) else {
        return;
    };
    for diagnostic in diagnostics {
        let Some(overlap) = diagnostic.get_mut("overlap").and_then(Value::as_object_mut) else {
            continue;
        };
        let Some(sha) = overlap.get("after_sha256").and_then(Value::as_str) else {
            continue;
        };
        // This is an equality reference to a literal digest, not an
        // attribution to the other path or proof that overlapping fixes ran.
        if let Some(Some(index)) = changes_by_digest.get(sha)
            && !overlap.contains_key("after_sha256_from_change")
        {
            overlap.shift_remove("after_sha256");
            overlap.insert("after_sha256_from_change".into(), Value::from(*index));
        }
    }
}

fn compact_failed_action_echoes(raw: &Value, printed: &mut serde_json::Map<String, Value>) {
    if raw["tool_failure"]["execution_state"] != "not_started" || raw["tool_failure"]["effects"] != "none" {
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

/// Coordinates repeat the same field names for each hit. Keep all positions,
/// totals, coverage, hydrated ranges and the original continuation recipe.
fn compact_printed_search_matches(printed: &mut serde_json::Map<String, Value>) {
    let Some(results) = printed.get_mut("results").and_then(Value::as_array_mut) else {
        return;
    };
    for row in results {
        if row["selector"]["kind"] != "search" {
            continue;
        }
        let selector = &row["selector"];
        let body = &row["value"];
        let repeated = ["query", "start_byte", "regex"].map(|key| {
            (key, selector.get(key).is_some_and(|arg| body.get(key) == Some(arg)))
        });
        let Some(value) = row.get_mut("value").and_then(Value::as_object_mut) else {
            continue;
        };
        for (key, same) in repeated {
            if same {
                value.shift_remove(key);
            }
        }
        if let Some(count) = value.get("matches").and_then(Value::as_array).map(Vec::len)
            && value.get("matches_returned").and_then(Value::as_u64) == Some(count as u64)
        {
            value.shift_remove("matches_returned");
        }
        // An authoritative zero remainder already says the complete search
        // is exhausted. Partial counts and pending pages keep both fields.
        if value.get("coverage_complete").is_some_and(|v| v == true)
            && value.get("match_count_complete").is_none_or(|v| v == true)
            && value.get("remaining_match_count").and_then(Value::as_u64) == Some(0)
            && value.get("search_exhausted").is_some_and(|v| v == true)
        {
            value.shift_remove("search_exhausted");
        }
        if let Some(ranges) = value.get_mut("hydrated_ranges").and_then(Value::as_array_mut) {
            for range in ranges.iter_mut().filter_map(Value::as_object_mut) {
                let bytes = range.get("canonical_range").and_then(|range| {
                    range["end"].as_u64()?.checked_sub(range["start"].as_u64()?)
                });
                if bytes.is_some() && range.get("exact_bytes").and_then(Value::as_u64) == bytes {
                    range.shift_remove("exact_bytes");
                }
            }
        }
        let Some(hits) = value.get_mut("matches") else {
            continue;
        };
        let Some(matches) = hits.as_array().filter(|hits| (4..=8192).contains(&hits.len())) else {
            continue;
        };
        // Choose the smallest display without replacing the fallback for
        // search receipts with other row shapes.
        let general = (matches.len() >= 8)
            .then(|| pack_evidence_sequence(matches))
            .flatten();
        let native = (matches.len() <= 512)
            .then(|| compact_search_hit_table(matches))
            .flatten();
        let smallest = [general, native]
            .into_iter()
            .flatten()
            .map(|table| (table.to_string().len(), table))
            .min_by_key(|(bytes, _)| *bytes);
        if let Some((bytes, table)) = smallest
            && bytes < hits.to_string().len()
        {
            *hits = table;
        }
    }
}

/// Search hit coordinates stay exact. An index points into enclosing_items;
/// a null index represents the original absence of that optional field.
fn compact_search_hit_table(hits: &[Value]) -> Option<Value> {
    let mut coordinates = Vec::with_capacity(hits.len());
    let mut enclosing_items = Vec::new();
    let mut indices = std::collections::HashMap::new();
    for hit in hits {
        let fields = hit.as_object()?;
        let line = fields.get("line")?.as_u64()?;
        let end_line = fields.get("end_line")?.as_u64()?;
        let start = fields.get("start_byte")?.as_u64()?;
        let end = fields.get("end_byte")?.as_u64()?;
        let enclosing = fields.get("enclosing_item");
        if fields.len() != 4 + usize::from(enclosing.is_some())
            || line == 0
            || end_line < line
            || end < start
        {
            return None;
        }
        let index = if let Some(enclosing) = enclosing {
            let item = enclosing.as_object()?;
            // Key the full item, not its name; every range and diagnostic
            // must survive even when the same symbol name appears twice.
            Some(*indices.entry(enclosing.to_string()).or_insert_with(|| {
                let index = enclosing_items.len();
                enclosing_items.push(item);
                index
            }))
        } else {
            None
        };
        coordinates.push(([line, end_line, start, end], index));
    }
    let same_line = coordinates.iter().all(|(row, _)| row[0] == row[1]);
    let has_enclosing = !enclosing_items.is_empty();
    // A fixed-width match can carry the byte width once. Derive it from the
    // observed offsets rather than the query, including for regex or Unicode.
    let shared_width = coordinates
        .first()
        .map(|(first, _)| first[3] - first[2])
        .filter(|width| coordinates.iter().all(|(range, _)| range[3] - range[2] == *width));
    if !same_line && !has_enclosing && shared_width.is_none() {
        return None;
    }
    let mut columns = vec!["line"];
    if !same_line {
        columns.push("end_line");
    }
    columns.extend(["start_byte", "end_byte"]);
    if has_enclosing {
        columns.push("enclosing_item_index");
    }
    let rows: Vec<_> = coordinates
        .into_iter()
        .map(|([line, end_line, start, end], index)| {
            let mut row = vec![Value::from(line)];
            if !same_line {
                row.push(Value::from(end_line));
            }
            row.extend([Value::from(start), Value::from(end)]);
            if has_enclosing {
                row.push(index.map_or(Value::Null, Value::from));
            }
            row
        })
        .collect();
    let mut table = serde_json::json!({"columns": columns, "rows": rows});
    if same_line {
        table["end_line_equals_line"] = Value::Bool(true);
    }
    if has_enclosing {
        table["enclosing_items"] = serde_json::json!(enclosing_items);
    }
    if let Some(width) = shared_width
        && let Some(compact) = compact_search_end_offsets(&table, width)
        && compact.to_string().len() < table.to_string().len()
    {
        return Some(compact);
    }
    Some(table)
}

// Keep the established table if the width annotation would cost more.
fn compact_search_end_offsets(table: &Value, width: u64) -> Option<Value> {
    let mut compact = table.clone();
    let columns = compact.get_mut("columns")?.as_array_mut()?;
    let column = columns.iter().position(|name| name == "end_byte")?;
    columns.remove(column);
    for row in compact.get_mut("rows")?.as_array_mut()? {
        let cells = row.as_array_mut()?;
        cells.get(column)?;
        cells.remove(column);
    }
    compact["end_byte_equals_start_byte_plus"] = Value::from(width);
    Some(compact)
}

/// Keep the original-byte readback fact without printing the same digest
/// twice. A raw range with no snapshot digest never takes this path.
fn compact_original_readback_digest(printed: &mut serde_json::Map<String, Value>) {
    if printed.contains_key("readback_sha256_same_as") {
        return;
    }
    let Some(source) = printed.get("source_sha256").and_then(Value::as_str) else {
        return;
    };
    if source.len() == 64
        && source.bytes().all(|byte| byte.is_ascii_hexdigit())
        && printed.get("readback_sha256").and_then(Value::as_str) == Some(source)
    {
        printed.shift_remove("readback_sha256");
        printed.insert("readback_sha256_same_as".into(), Value::from("source_sha256"));
    }
}

fn compact_command_artifact_aliases(printed: &mut serde_json::Map<String, Value>) {
    let Some(reference) = printed.get("output_reference") else {
        return;
    };
    // Keep exact-range and bounded-tail recovery recipes independently.
    if reference["capture_complete"] != true
        || reference["retrieval_availability"] != "available"
        || reference["missing_bytes"] != 0
    {
        return;
    }
    let repeated_id = reference["artifact_id"].as_str().is_some_and(|id| {
        !id.is_empty() && printed.get("raw_output_artifact_id").and_then(Value::as_str) == Some(id)
    });
    if !repeated_id {
        return;
    }
    let repeated_size = reference["retained_bytes"].as_u64().is_some_and(|bytes| {
        printed.get("raw_output_artifact_bytes").and_then(Value::as_u64) == Some(bytes)
    });
    printed.shift_remove("raw_output_artifact_id");
    if repeated_size {
        printed.shift_remove("raw_output_artifact_bytes");
    }
}

/// Remove only complete CSI SGR color sequences. Unknown controls and partial
/// sequences are evidence, not formatting, and stay visible.
fn strip_command_sgr(output: &str) -> Option<String> {
    let bytes = output.as_bytes();
    let mut normalized = String::new();
    let mut last = 0;
    let mut cursor = 0;
    while cursor + 2 < bytes.len() {
        if bytes[cursor] != 0x1b || bytes[cursor + 1] != b'[' {
            cursor += 1;
            continue;
        }
        let mut end = cursor + 2;
        while end < bytes.len() && (bytes[end].is_ascii_digit() || matches!(bytes[end], b';' | b':')) {
            end += 1;
        }
        if end < bytes.len() && bytes[end] == b'm' {
            normalized.push_str(&output[last..cursor]);
            last = end + 1;
            cursor = last;
        } else {
            cursor += 1;
        }
    }
    if last == 0 {
        return None;
    }
    normalized.push_str(&output[last..]);
    Some(normalized)
}

fn is_complete_read(tool: &ToolName, raw: &Value) -> bool {
    tool.namespace.is_none()
        && matches!(tool.name.as_str(), "read_file" | "read_tool_output")
        && raw["complete"] == true
        && raw.get("tool_failure").is_none()
        && raw["results"].as_array().is_some_and(|rows| {
            !rows.is_empty()
                && rows.iter().all(|row| row["status"] == "ok" && row["complete"] == true)
        })
}

/// A delivered read prints its content and the identity later edits and recoveries use. Flags
/// that only restate success go, and so do ranges that only restate the selector or the whole
/// source. Scripts keep the native value, and a partial or failed read prints in full.
fn compact_complete_read(raw: &Value, printed: &mut serde_json::Map<String, Value>) {
    printed.shift_remove("complete");
    // Whole-file coverage is independent of selection success and stays explicit.
    if raw["retained_artifact_complete"] == true {
        printed.shift_remove("retained_artifact_complete");
    }
    if raw["environment_id"] == "local" {
        printed.shift_remove("environment_id");
    }
    if raw["file_complete"] == true {
        printed.shift_remove("canonical_bytes");
    }
    // Recovered log text is the evidence here; read_file keeps the hash patches anchor on.
    if raw.get("source_sha256").is_none() {
        printed.shift_remove("canonical_sha256");
    }
    // historical_authenticity stays in both values: "unverified" is a verdict, not
    // restated success, and an omitted field would read as success here.
    let whole_source = raw["file_complete"] == true
        && raw["results"].as_array().is_some_and(|rows| rows.len() == 1);
    let Some(rows) = printed.get_mut("results").and_then(Value::as_array_mut) else {
        return;
    };
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        row.shift_remove("status");
        row.shift_remove("complete");
        compact_structured_row(row);
        compact_outline_row(row);
        // A complete selection need not cover the file or encode source
        // offsets (for example, a line window). Keep independent coordinates.
        let Some((start, end)) = row.get("selector").and_then(exact_byte_selector_key) else {
            continue;
        };
        let range_is_alias = row.get("canonical_range").and_then(Value::as_object)
            .is_some_and(|range| {
                range.len() == 2 && range.get("start").and_then(Value::as_u64) == Some(start)
                    && range.get("end").and_then(Value::as_u64) == Some(end)
            });
        if range_is_alias {
            row.shift_remove("canonical_range");
        }
        // For the lone whole-file text slice the UTF-8 text itself supplies
        // both offsets. A raw encoded byte read still keeps the byte selector.
        if raw["read_mode"] != "byte_ranges"
            && whole_source && range_is_alias && start == 0
            && raw["canonical_bytes"].as_u64() == Some(end)
            && row.get("text").and_then(Value::as_str)
                .is_some_and(|text| u64::try_from(text.len()).ok() == Some(end))
        {
            row.shift_remove("selector");
        }
    }
}

/// Outline navigation keeps exact section IDs, signatures, source ranges and all
/// parse/test diagnostics. Only exact aliases and negative truncation markers
/// disappear from printing; the native result remains unchanged.
fn compact_outline_row(row: &mut serde_json::Map<String, Value>) {
    let outline = row.get("selector").is_some_and(|selector| {
        selector["kind"] == "section"
            && selector["id"].as_str().is_some_and(|id| {
                id == "outline" || id.starts_with("outline:")
            })
    });
    if !outline {
        return;
    }
    let Some(items) = row.get_mut("value")
        .and_then(|value| value.get_mut("details"))
        .and_then(|details| details.get_mut("items"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for item in items.iter_mut().filter_map(Value::as_object_mut) {
        if item.get("name").is_some_and(Value::is_string)
            && item.get("qualified_name") == item.get("name")
        {
            item.shift_remove("qualified_name");
        }
        if item.get("start_line").is_some_and(Value::is_u64)
            && item.get("definition_line") == item.get("start_line")
        {
            item.shift_remove("definition_line");
        }
        for key in ["signature_truncated", "title_truncated"] {
            if item.get(key) == Some(&Value::Bool(false)) {
                item.shift_remove(key);
            }
        }
    }
}

/// A clean structured page prints its rows and the selector fields that were not defaults.
fn compact_structured_row(row: &mut serde_json::Map<String, Value>) {
    let Some(selector) = row.get_mut("selector").and_then(Value::as_object_mut)
        .filter(|selector| selector.get("kind").is_some_and(|kind| kind == "structured"))
    else {
        return;
    };
    let is_empty = |value: &Value| value.as_array().is_some_and(Vec::is_empty);
    selector.retain(|key, value| match key.as_str() {
        "fields" | "filters" => !is_empty(value),
        "pointer" => value != "",
        "malformed_rows" => value != "error",
        "start_row" => value != 1,
        "max_rows" => value != 100,
        _ => true,
    });
    let Some(page) = row
        .get_mut("value")
        .and_then(Value::as_object_mut)
        .filter(|page| page.get("rows").is_some_and(Value::is_array))
    else {
        return;
    };
    let compact_values = page.get("coverage_complete").is_some_and(|value| value == true)
        && page.get("rows_exhausted").is_some_and(|value| value == true)
        && page.get("malformed_rows").is_some_and(|value| value == 0)
        && page.get("errors").is_none_or(is_empty);
    let delivered = page["rows"].as_array().map(Vec::len);
    page.retain(|key, value| match key.as_str() {
        "errors" => !is_empty(value),
        "malformed_rows" => value != 0,
        "rows_exhausted" | "coverage_complete" => value != true,
        "rows_scanned" => value.as_u64().map(|scanned| scanned as usize) != delivered,
        _ => true,
    });
    if compact_values {
        compact_clean_structured_page(page);
    }
}

/// Only complete, exhausted typed pages arrive here. Every encoding keeps
/// input row identities, field presence, and exact JSON values recoverable.
fn compact_clean_structured_page(page: &mut serde_json::Map<String, Value>) {
    if page.get("rows").and_then(Value::as_array).is_some_and(|rows| (8..=256).contains(&rows.len())) {
        // Genuinely sparse rows cannot also meet the uniform-column rule.
        if !pack_sparse_page_values(page) {
            pack_complete_page_columns(page);
            if page.get("value_columns").is_some() {
                pack_shared_page_columns(page);
                pack_page_string_dictionaries(page);
            }
        }
    }
    compact_consecutive_page_rows(page);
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

fn pack_sparse_page_values(page: &mut serde_json::Map<String, Value>) -> bool {
    if page.contains_key("sparse_value_columns") || page.contains_key("value_columns") {
        return false;
    }
    let Some(rows) = page.get_mut("rows").and_then(Value::as_array_mut) else { return false; };
    let mut positions = HashMap::new();
    let mut keys = Vec::new();
    let mut presence_count = None;
    let mut sparse = false;
    let mut literal_bytes = 0usize;
    let mut positional_bytes = 0usize;
    for row in rows.iter() {
        if !row["row"].is_u64() { return false; }
        let Some(values) = row["value"].as_object() else { return false; };
        sparse |= presence_count.replace(values.len()).is_some_and(|n| n != values.len());
        for key in values.keys() {
            if !key.starts_with('/') { return false; }
            let (position, key_bytes) = *positions.entry(key.as_str()).or_insert_with(|| {
                let position = keys.len();
                keys.push(key.as_str());
                (position, encoded_json_len(key))
            });
            if keys.len() > 64 { return false; }
            // Object key + colon versus pair brackets + index + comma.
            // Values, row metadata and the surrounding delimiters are unchanged.
            literal_bytes = literal_bytes.saturating_add(key_bytes.saturating_add(1));
            positional_bytes = positional_bytes.saturating_add(if position < 10 { 4 } else { 5 });
        }
    }
    sparse |= presence_count.is_some_and(|width| width < keys.len());
    let header = "sparse_value_columns";
    if !sparse || keys.len() < 2 || positional_bytes
        .saturating_add(encoded_json_len(&header))
        .saturating_add(encoded_json_len(&keys))
        .saturating_add(2) >= literal_bytes
    {
        return false;
    }

    let keys: Vec<String> = keys.into_iter().map(str::to_owned).collect();
    let positions: HashMap<_, _> = keys.iter().enumerate().map(|(i, key)| (key.as_str(), i)).collect();
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        if let Some(Value::Object(values)) = row.shift_remove("value") {
            // Each pair distinguishes a present null from an omitted field.
            let pairs = values.into_iter().map(|(key, value)| {
                Value::Array(vec![Value::from(positions[key.as_str()]), value])
            }).collect();
            row.insert("value".into(), Value::Array(pairs));
        }
    }
    page.insert(header.into(), serde_json::json!(keys));
    true
}

fn pack_shared_page_columns(page: &mut serde_json::Map<String, Value>) {
    if page.contains_key("value_shared_fields") { return; }
    let Some(columns) = page.get("value_columns").and_then(Value::as_array) else { return; };
    let Some(rows) = page.get("rows").and_then(Value::as_array) else { return; };
    let Some(first) = rows.first().and_then(|r| r["value"].as_array()) else { return; };
    if !rows.iter().all(|row| row["value"].as_array().is_some_and(|values| values.len() == columns.len())) {
        return;
    }
    let mut shared = Vec::new();
    let mut key_bytes = 0usize;
    let mut value_bytes = 0usize;
    for (column, key) in columns.iter().enumerate() {
        let Some(field) = key.as_str() else { return; };
        let sample = &first[column];
        if rows.iter().all(|row| row["value"].get(column)
            .is_some_and(|value| exact_shared_value(value, sample))) {
            shared.push((column, field, sample));
            key_bytes = key_bytes.saturating_add(encoded_json_len(key));
            value_bytes = value_bytes.saturating_add(encoded_json_len(sample));
        }
    }
    if shared.is_empty() { return; }
    let commas_removed = shared.len().min(columns.len().saturating_sub(1));
    let removed = key_bytes.saturating_add(commas_removed).saturating_add(
        value_bytes.saturating_add(commas_removed).saturating_mul(rows.len()),
    );
    let header = "value_shared_fields";
    let added = encoded_json_len(&header).saturating_add(3 + 2 * shared.len())
        .saturating_add(key_bytes).saturating_add(value_bytes);
    if added >= removed { return; }

    let mut keep = vec![true; columns.len()];
    let shared = shared.into_iter().map(|(column, field, sample)| {
        keep[column] = false;
        (field.to_owned(), sample.clone())
    }).collect();
    let retain_columns = |values: &mut Vec<Value>| {
        let mut flags = keep.iter();
        values.retain(|_| flags.next() == Some(&true));
    };
    if let Some(columns) = page.get_mut("value_columns").and_then(Value::as_array_mut) {
        retain_columns(columns);
    }
    if let Some(rows) = page.get_mut("rows").and_then(Value::as_array_mut) {
        for values in rows.iter_mut().filter_map(|row| row["value"].as_array_mut()) {
            retain_columns(values);
        }
    }
    page.insert(header.into(), Value::Object(shared));
}

fn exact_shared_value(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => {
            // IEEE equality also equates -0.0 and 0.0: their exact encodings
            // differ and this distinction can be visible to the consumer.
            left == right && left.as_f64().map(f64::to_bits) == right.as_f64().map(f64::to_bits)
        }
        (Value::Array(left), Value::Array(right)) => left.len() == right.len()
            && left.iter().zip(right).all(|(left, right)| exact_shared_value(left, right)),
        (Value::Object(left), Value::Object(right)) => left.len() == right.len()
            && left.iter().zip(right).all(|((key, left), (other, right))| {
                key == other && exact_shared_value(left, right)
            }),
        _ => left == right,
    }
}

fn pack_page_string_dictionaries(page: &mut serde_json::Map<String, Value>) {
    if page.contains_key("value_string_dictionaries") { return; }
    let Some(columns) = page.get("value_columns").and_then(Value::as_array) else { return; };
    let Some(rows) = page.get("rows").and_then(Value::as_array) else { return; };
    let mut candidates = Vec::new();
    let mut saved = 0usize;
    for (column, field) in columns.iter().enumerate() {
        let Some(field) = field.as_str() else { return; };
        let Some(strings) = rows.iter().map(|row| row["value"].get(column)?.as_str())
            .collect::<Option<Vec<_>>>() else { continue; };
        let mut lookup = HashMap::new();
        let mut dictionary = Vec::new();
        let mut indices = Vec::with_capacity(strings.len());
        for string in strings.iter().copied() {
            indices.push(*lookup.entry(string).or_insert_with(|| {
                let index = dictionary.len();
                dictionary.push(string);
                index
            }));
        }
        if dictionary.len() == strings.len() { continue; }
        let entry_bytes = encoded_json_len(&field).saturating_add(1)
            .saturating_add(encoded_json_len(&dictionary));
        let old_values = encoded_json_len(&strings);
        let new_values = encoded_json_len(&indices);
        let delta = old_values.saturating_sub(new_values.saturating_add(entry_bytes));
        if delta <= 1 { continue; }
        saved = saved.saturating_add(delta);
        candidates.push((column, field, dictionary, indices));
    }

    // Page comma + field name + colon + braces + dictionary entry commas.
    let header = "value_string_dictionaries";
    if candidates.is_empty() || saved <= encoded_json_len(&header).saturating_add(3 + candidates.len()) {
        return;
    }
    let candidates: Vec<_> = candidates.into_iter().map(|(column, field, values, indices)| {
        (column, field.to_owned(), serde_json::json!(values), indices)
    }).collect();
    let Some(rows) = page.get_mut("rows").and_then(Value::as_array_mut) else { return; };
    let mut dictionaries = serde_json::Map::new();
    for (column, field, dictionary, indices) in candidates {
        for (row, index) in rows.iter_mut().zip(indices) {
            row["value"][column] = Value::from(index);
        }
        dictionaries.insert(field, dictionary);
    }
    page.insert(header.into(), Value::Object(dictionaries));
}

fn compact_consecutive_page_rows(page: &mut serde_json::Map<String, Value>) {
    if page.contains_key("rows_begin_at") { return; }
    let Some(rows) = page.get_mut("rows").and_then(Value::as_array_mut).filter(|r| r.len() >= 8) else {
        return;
    };
    let Some(first) = rows.first().and_then(|row| row["row"].as_u64()) else { return; };
    if first == 0 || !rows.iter().enumerate().all(|(i, row)| {
        row.is_object()
            && row["row"].as_u64().is_some_and(|number| first.checked_add(i as u64) == Some(number))
    }) {
        return;
    }
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        row.shift_remove("row");
    }
    page.insert("rows_begin_at".into(), Value::from(first));
}

/// Use positional values only on uniform exact pages. Do not drop row
/// identities, fields, or sparse/malformed data. Native values are unchanged.
fn pack_complete_page_columns(page: &mut serde_json::Map<String, Value>) {
    if page.contains_key("value_columns") { return; }
    let Some(rows) = page.get_mut("rows").and_then(Value::as_array_mut) else { return; };
    let Some(first) = rows[0].get("value").and_then(Value::as_object) else { return; };
    if !(2..=32).contains(&first.len()) || first.keys().any(|key| !key.starts_with('/')) {
        return;
    }
    let keys: Vec<_> = first.keys().cloned().collect();
    // Delimiters and values are unchanged; only the repeated JSON field
    // names and colons are removed. Charge the one-time array and field label.
    if encoded_json_len(&keys).saturating_sub(1).saturating_mul(rows.len() - 1) < 160
        || !rows.iter().all(|row| row["value"].as_object().is_some_and(|values| {
            values.len() == keys.len() && keys.iter().all(|key| values.contains_key(key))
        }))
    {
        return;
    }
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        if let Some(Value::Object(mut values)) = row.shift_remove("value") {
            let values = keys.iter().filter_map(|key| values.shift_remove(key)).collect();
            row.insert("value".into(), Value::Array(values));
        }
    }
    page.insert("value_columns".into(), serde_json::json!(keys));
}

/// A settled result whose print can drop what only matters when something went wrong: every
/// call repeats these fields, and later requests carry each print. A plain nonzero exit with
/// complete capture counts: its output and status are the news. Scripts keep the whole native
/// value, and any partial or uncertain outcome prints in full.
enum RoutineSuccess {
    Command,
    FinishedPoll,
    RunningCommand,
    Patch,
    Listing,
}

impl RoutineSuccess {
    fn of(tool: &ToolName, raw: &Value) -> Option<Self> {
        let is_true = |key: &str| raw.get(key) == Some(&Value::Bool(true));
        let is_empty = |key: &str| raw[key].as_array().is_some_and(Vec::is_empty);
        if is_listing_tool(tool) && raw["effective_walk_options"].is_object() {
            return (is_true("complete")
                && raw["truncated"] == false
                && raw["limits_clamped"] == false
                && is_empty("errors")
                && is_empty("unexplored"))
                .then_some(Self::Listing);
        }
        if tool.namespace.is_some() {
            return None;
        }
        match tool.name.as_str() {
            "exec_command" | "write_stdin" => {
                let healthy = raw.get("error").is_none_or(Value::is_null)
                    && raw["stream_chunks_complete"] != false
                    && raw["output_reduced"] != true;
                let finished = raw["exit_code"].is_number()
                    && raw["execution_state"] == "exited"
                    && raw.get("session_id").is_none_or(Value::is_null);
                if !healthy {
                    None
                } else if raw["execution_state"] == "running" && raw["session_id"].is_number() {
                    Some(Self::RunningCommand)
                } else if !finished {
                    None
                } else if is_true("streams_complete") {
                    Some(Self::Command)
                } else {
                    // The last poll shows only its own delta; the retained log holds the rest.
                    (tool.name == "write_stdin"
                        && is_true("retained_artifact_complete")
                        && raw.get("recovery").and_then(command_recovery_selectors).is_some())
                    .then_some(Self::FinishedPoll)
                }
            }
            "apply_patch" => (is_true("success")
                && is_true("changes_exact")
                && raw["outcome"] == "committed"
                && raw.get("tool_failure").is_none()
                && raw.get("retry").is_none())
                .then_some(Self::Patch),
            _ => None,
        }
    }

    fn compact(self, raw: &Value, printed: &mut serde_json::Map<String, Value>) {
        let remove = |printed: &mut serde_json::Map<String, Value>, keys: &[&str]| {
            for key in keys {
                printed.shift_remove(*key);
            }
        };
        match self {
            Self::Command | Self::FinishedPoll | Self::RunningCommand => {
                remove(
                    printed,
                    &[
                        "stream_ranges",
                        "stream_chunks_complete",
                        "current_chunk_display_complete",
                        "delivered_view_bytes",
                        "rendered_view_bytes",
                        "represented_producer_bytes",
                        "produced_stdout_bytes",
                        "cumulative_streams_complete",
                        "retained_artifact_complete",
                        "process_exited",
                    ],
                );
                // A merged preview cannot establish pipe separation. When both
                // pipes carry data, keep the fact that the native receipt has
                // them separately, without printing their bodies twice.
                if matches!(self, Self::Command)
                    && raw["streams_complete"] == true
                    && ["stdout", "stderr"].iter().all(|key| {
                        raw.get(*key).and_then(Value::as_str).is_some_and(|s| !s.is_empty())
                    })
                {
                    printed.insert("streams_complete".into(), Value::Bool(true));
                }
                // Unusual launches keep their receipt, and so does a command that really failed:
                // what ran can be the cause. A search miss or a confirmed cancellation did not.
                let shutdown = raw.pointer("/session_capabilities/shutdown");
                let failed = !matches!(self, Self::RunningCommand)
                    && raw["exit_code"] != 0
                    && raw["search_no_match"] != true
                    && shutdown.is_none_or(|status| status != "shutdown_confirmed");
                if !failed
                    && raw
                        .get("environment_receipt")
                        .and_then(routine_launch_receipt)
                        .is_some()
                {
                    printed.shift_remove("environment_receipt");
                }
                if matches!(self, Self::RunningCommand) {
                    // The next poll or await needs the handle and its capabilities. The log
                    // stays reachable by artifact id, and the terminal result names its route.
                    remove(printed, &["exit_code", "output_reference", "raw_output_artifact_bytes"]);
                } else {
                    // A cancellation's nonzero exit code does not say the process is gone, and
                    // cells spent a generation asking. Every other finish needs no such word.
                    if shutdown.is_none() {
                        printed.shift_remove("execution_state");
                    }
                    // A finished process has no capabilities left; its shutdown state is the
                    // one fact here that the exit code does not already give.
                    let no_capabilities = printed
                        .get_mut("session_capabilities")
                        .and_then(Value::as_object_mut)
                        .is_some_and(|capabilities| {
                            capabilities.retain(|key, _| key == "shutdown");
                            capabilities.is_empty()
                        });
                    if no_capabilities {
                        printed.shift_remove("session_capabilities");
                    }
                }
                if matches!(self, Self::FinishedPoll) {
                    // The exact gap selector and the reference's bounded tail can
                    // recover different ranges. Keep both; remove only proven aliases.
                    compact_command_artifact_aliases(printed);
                    // A drained poll can have a complete script-only transcript
                    // and an empty displayed chunk. Keep the native route unless
                    // the displayed output already contains the exact transcript.
                    if raw["retained_output_complete"] == true
                        && raw["retained_output"].as_str().is_some_and(|retained| {
                            printed.get("output").and_then(Value::as_str) == Some(retained)
                        })
                    {
                        printed.shift_remove("recovery");
                        if printed.get("recovery_scope").is_some_and(|scope| scope == "retained_command_log") {
                            printed.shift_remove("recovery_scope");
                        }
                    }
                } else if printed.get("output").and_then(Value::as_str).is_some_and(str::is_empty)
                    && printed.get("output_reference").is_some_and(|reference| {
                        reference["retrieval_availability"] == "unavailable"
                            && reference["artifact_id"].is_null()
                            && reference["retained_bytes"] == 0
                    })
                {
                    // An empty display does not by itself prove an empty artifact.
                    printed.shift_remove("output_reference");
                }
            }
            Self::Patch => {
                remove(printed, &["operation_id", "multi_file_atomic", "manifest"]);
                let mut no_diagnostics = false;
                if let Some(diagnostics) = printed
                    .get_mut("diagnostics")
                    .and_then(Value::as_array_mut)
                {
                    diagnostics.retain_mut(|note| {
                        if note["kind"] == "historical_reversal_check_skipped" {
                            return false;
                        }
                        compact_unreported_patch_review(note);
                        true
                    });
                    no_diagnostics = diagnostics.is_empty();
                }
                if no_diagnostics {
                    printed.shift_remove("diagnostics");
                }
                if let Some(changes) = printed.get_mut("changes").and_then(Value::as_array_mut) {
                    for change in changes.iter_mut().filter_map(Value::as_object_mut) {
                        if change.get("move_path").is_some_and(Value::is_null) {
                            change.shift_remove("move_path");
                        }
                        if change.get("outcome").is_some_and(|outcome| outcome == "committed") {
                            change.shift_remove("outcome");
                        }
                        // The paired change-only coordinates are for review_patch;
                        // keep the existing contextual headers in ordinary displays.
                        change.shift_remove("changed_headers");
                        if change.get("diff_complete") == Some(&Value::Bool(true)) {
                            remove(change, &["diff_complete", "diff_bytes"]);
                            // Completeness of a header list does not mean it includes diff bodies.
                            if change.get("diff_format").is_none_or(Value::is_null) {
                                change.shift_remove("diff_format");
                            }
                        }
                        // The committed hash is what a later guard or freshness check names.
                        if let Some(receipt) =
                            change.get_mut("write_receipt").and_then(Value::as_object_mut)
                        {
                            receipt.shift_remove("bytes");
                        }
                    }
                }
            }
            Self::Listing => {
                remove(
                    printed,
                    &[
                        "effective_walk_options",
                        "limits_clamped",
                        "errors",
                        "truncated",
                        "unexplored",
                        "continuation_policy",
                    ],
                );
                // A filtered scope stays visible.
                if raw.pointer("/effective_walk_options/apply_gitignore") == Some(&Value::Bool(true)) {
                    printed.insert("gitignore_applied".into(), Value::Bool(true));
                }
            }
        }
        if printed.get("environment_id").is_some_and(|id| id == "local") {
            printed.shift_remove("environment_id");
        }
    }
}

/// The unchanged v1 no-report placeholder contains no observed evidence.
/// Preserve the unknown status; only the exact default shape can be compacted.
fn compact_unreported_patch_review(note: &mut Value) {
    static UNREPORTED: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    if note["kind"] != "prior_evidence_review" || note["status"] != "not_reported" {
        return;
    }
    let default = UNREPORTED.get_or_init(|| serde_json::json!({
        "kind": "prior_evidence_review",
        "schema_version": 1,
        "advisory_only": true,
        "status": "not_reported",
        "consideration": "unknown",
        "observation_boundary": "before_patch_dispatch",
        "provider_delivery": "not_measured",
        "applicability": "agent_reported_not_semantically_verified",
        "coverage": "same-turn local full-read read_file snapshots only; other tools, prior turns and omitted reads remain unknown"
    }));
    if *note == *default {
        *note = serde_json::json!({
            "kind": "prior_evidence_review",
            "status": "not_reported",
            "consideration": "unknown",
        });
    }
}

/// Search coordinates and hydrated evidence remain inline. Only omit aliases
/// derivable from that same result, never a recovery path for missing context.
fn project_search_metadata(result: &mut serde_json::Map<String, Value>) {
    if result.get("status").and_then(Value::as_str) != Some("ok")
        || result
            .get("selector")
            .and_then(|selector| selector["kind"].as_str())
            != Some("search")
    {
        return;
    }
    let redundant_children = result
        .get("child_selectors")
        .and_then(Value::as_array)
        .zip(
            result
                .get("value")
                .and_then(|value| value["hydrated_ranges"].as_array()),
        )
        .is_some_and(|(children, ranges)| {
            !children.is_empty()
                && children.len() == ranges.len()
                && children.iter().zip(ranges).all(|(child, range)| {
                    range.get("selector") == Some(child)
                        && (range.get("text").is_some_and(Value::is_string)
                            || range.get("data_base64").is_some_and(Value::is_string))
                })
        });
    if redundant_children {
        result.shift_remove("child_selectors");
    }
}

/// Keep the committed delta, retry receipt and diagnostics. Omit only an
/// exact generic summary or an exact mirror of the typed owner's diagnosis.
fn patch_without_repeated_summary(raw: &Value) -> Option<Value> {
    let object = raw.as_object()?;
    let mut projected = object.clone();
    if raw["success"] == true
        && raw["changes_exact"] == true
        && let (Some(text), Some(changes)) = (raw["text"].as_str(), raw["changes"].as_array())
        && generic_patch_summary(text, changes)
    {
        projected.shift_remove("text");
    } else if raw["success"] == false
        && raw["tool_failure"]["execution_state"] == "not_started"
        && raw["tool_failure"]["effects"] == "none"
        && let Some(diagnostic) = raw["text"].as_str()
            .and_then(|text| text.strip_prefix("apply_patch verification failed: "))
    {
        let details = &raw["tool_failure"]["details"];
        let owner_diagnostic = details["owner_diagnostic"].as_str();
        if owner_diagnostic == Some(diagnostic)
            || details["revision_guard_diagnostic"].as_str() == Some(diagnostic)
        {
            projected.shift_remove("text");
        }
        if owner_diagnostic == Some(diagnostic)
            && let Some((reason, source)) = diagnostic.split_once("\nFile: ")
            && reason.starts_with("Invalid codex-replace in ")
            && reason.ends_with(": every chunk must be count-guarded; do not mix with line hunks")
            && let Some((identity, _)) = source.split_once("\nExpected patch excerpt (bounded;")
        {
            projected["tool_failure"]["details"]["owner_diagnostic"] =
                Value::String(format!("{reason}\nFile: {identity}"));
        }
    }
    omit_first_attempt_history(&mut projected);
    // Register even when nothing can be removed: fallback display must not
    // replace a partial delta or custom diagnostic with a generic success.
    Some(Value::Object(projected))
}

/// Display each typed conflict body once without hiding unique repair notes
/// or changing the native patch receipt.
fn reference_printed_patch_conflict_duplicates(raw: &Value, projected: &mut Value) {
    if raw["success"] != false
        || raw["tool_failure"]["execution_state"] != "not_started"
        || raw["tool_failure"]["effects"] != "none"
    {
        return;
    }
    let guard_report_path = "/tool_failure/details/revision_guard_diagnostic";
    if let Some(report) = raw.pointer(guard_report_path).and_then(Value::as_str)
        && projected.pointer(guard_report_path).and_then(Value::as_str) == Some(report)
        && let Some(text) = projected["text"].as_str()
        && let Some(suffix) = text
            .strip_prefix("apply_patch verification failed: ")
            .and_then(|body| body.strip_prefix(report))
    {
        let reference = serde_json::json!({
            "prefix": "apply_patch verification failed: ",
            "same_as": "tool_failure.details.revision_guard_diagnostic",
            "suffix": suffix,
        });
        if reference.to_string().len() < text.len() {
            projected["text"] = reference;
        }
    }
    let conflict_path = "/tool_failure/details/conflicts/0";
    let Some(conflict) = raw.pointer(conflict_path) else {
        return;
    };
    if projected.pointer(conflict_path) != Some(conflict) {
        return;
    }
    let Some(diagnostics) = projected.get_mut("diagnostics").and_then(Value::as_array_mut) else {
        return;
    };
    const IDENTITY: [(&str, &str); 7] = [
        ("canonical_path", "path"),
        ("hunk_ordinal", "hunk"),
        ("chunk_ordinal", "chunk"),
        ("kind", "kind"),
        ("current_content_sha256", "current_content_sha256"),
        ("current_line_start", "current_line_start"),
        ("current_line_end", "current_line_end"),
    ];
    for diagnostic in diagnostics {
        if !IDENTITY.iter().all(|(diagnostic_key, conflict_key)| {
            conflict.get(*conflict_key).is_some_and(|value| {
                !value.is_null() && diagnostic.get(*diagnostic_key) == Some(value)
            })
        }) || diagnostic.get("edits_result_of_hunk").filter(|v| !v.is_null())
            != conflict.get("edits_result_of_hunk").filter(|v| !v.is_null())
        {
            continue;
        }
        for field in ["current_excerpt", "expected_excerpt"] {
            if let Some(excerpt) = conflict[field].as_str()
                && diagnostic[field].as_str() == Some(excerpt)
            {
                let reference = serde_json::json!({
                    "same_as": format!("tool_failure.details.conflicts[0].{field}"),
                });
                if reference.to_string().len() < excerpt.len() {
                    diagnostic[field] = reference;
                }
            }
        }
    }
}

/// The generic summary names each file as the patch wrote it, while the delta
/// carries resolved paths. Lines must match the delta's kinds and order.
fn generic_patch_summary(text: &str, changes: &[Value]) -> bool {
    let Some(lines) = text.strip_prefix("Success. Updated the following files:\n") else {
        return false;
    };
    let lines = match lines.strip_suffix('\n') {
        Some(lines) => lines.split('\n').collect::<Vec<_>>(),
        None if lines.is_empty() => Vec::new(),
        None => return false,
    };
    lines.len() == changes.len()
        && lines.iter().zip(changes).all(|(line, change)| {
            let (prefix, Some(path)) = (
                match change["kind"].as_str() {
                    Some("add") => "A ",
                    Some("delete") => "D ",
                    Some("update") => "M ",
                    _ => return false,
                },
                change["path"].as_str(),
            ) else {
                return false;
            };
            let Some(written) = line.strip_prefix(prefix) else {
                return false;
            };
            match change.get("move_path").filter(|v| !v.is_null()) {
                None => names_resolved_path(written, path),
                Some(destination) => {
                    prefix == "M "
                        && destination.as_str().is_some_and(|destination| {
                            written.split_once(" -> ").is_some_and(|(from, to)| {
                                names_resolved_path(from, path)
                                    && names_resolved_path(to, destination)
                            })
                        })
                }
            }
        })
}

/// The committed summary can use relative spelling while the change records
/// use resolved paths. Compare exact components; case can distinguish files
/// even on Windows, and backslash can be a filename byte on Unix.
fn names_resolved_path(written: &str, resolved: &str) -> bool {
    let windows = matches!(resolved.as_bytes(), [drive, b':', b'/' | b'\\', ..]
        if drive.is_ascii_alphabetic()) || resolved.starts_with("\\\\");
    let (written, resolved) = if windows {
        (std::borrow::Cow::Owned(written.replace('\\', "/")),
         std::borrow::Cow::Owned(resolved.replace('\\', "/")))
    } else {
        (std::borrow::Cow::Borrowed(written), std::borrow::Cow::Borrowed(resolved))
    };
    let written = written.strip_prefix("./").unwrap_or(&written);
    !written.is_empty()
        && !written.split('/').any(|component| component == "..")
        && (resolved == written
            || (!written.starts_with('/')
                && resolved.strip_suffix(written).is_some_and(|head| head.ends_with('/'))))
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
                    | "obligations" | "completion_authority" | "lineage_complete"
                    | "pinned_requirements" | "remaining_requirements" | "inventory"
            )
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<serde_json::Map<_, _>>();
    let mut projected = projected;
    // Retain literal scope here. Only request assembly can prove the
    // original user input still precedes this result after compaction.
    if let Some(revisions) = raw["lineage"].get("step_revisions") {
        projected.insert("step_revisions".into(), revisions.clone());
    }
    if raw.get("tool_failure").is_none() {
        receipts::delegation_inventory(&mut projected);
    }
    Some(Value::Object(projected))
}

/// The multi-agent task read under any configured non-MCP namespace, under its
/// plain name (no namespace tools), or in its rendered nested-result name.
/// Code Mode's runtime display recipes (code-mode-runtime tool_result_to_v8)
/// see the real ToolName, so they cover the first two; the rendered
/// `<ns>__get_agent_task` form reaches this only from core's projection of
/// displayed nested results (ToolName::plain of the result's tool name).
/// MCP tools keep their own projection.
fn is_get_agent_task(tool: &ToolName) -> bool {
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
fn compact_submitted_receipt(tool: &ToolName, raw: &Value) -> Option<Value> {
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
fn grouped_findings_without_repeated_evidence(tool: &ToolName, raw: &Value) -> Option<Value> {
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
fn task_without_repeated_capsule_values(raw: &Value) -> Option<Value> {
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
