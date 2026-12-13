//! Display-only details. The script receipt and its selectors remain native.
use super::encoded_json_len;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

/// A successful line selector may have ended at EOF before its requested end.
/// Do not infer omitted intervals from displayed text or from a partial page.
pub(super) fn line_coverage(raw: &Value, printed: &mut Map<String, Value>) {
    let Some(total) = raw["total_lines"].as_u64() else {
        return;
    };
    let Some(rows) = printed.get_mut("results").and_then(Value::as_array_mut) else {
        return;
    };
    if let [only] = rows.as_slice()
        && only["selector"]["end"].as_u64().is_none_or(|end| end <= total)
    {
        return;
    }
    let mut previous = None;
    let mut gaps = Vec::new();
    let mut ordered = raw["file_complete"] == false && raw.get("continuation").is_none();
    for (index, shown) in rows.iter_mut().enumerate() {
        let row = &raw["results"][index];
        let selector = &row["selector"];
        let span = &row["canonical_range"];
        let (Some(start), Some(requested), Some(from), Some(until), Some(text)) = (
            selector["start"].as_u64(),
            selector["end"].as_u64(),
            span["start"].as_u64(),
            span["end"].as_u64(),
            row["text"].as_str(),
        ) else {
            ordered = false;
            continue;
        };
        let end = requested.min(total);
        if selector["kind"] != "lines"
            || start == 0
            || end < start
            || row.get("continuation").is_some()
            || shown["selector"] != *selector
            || shown["text"] != row["text"]
            || raw["canonical_bytes"].as_u64().is_none_or(|bytes| until > bytes)
            || until.checked_sub(from) != Some(text.len() as u64)
            || text.lines().count() as u64 != end - start + 1
        {
            ordered = false;
            continue;
        }
        if requested > total
            && raw["canonical_bytes"] == until
            && shown.get("actual_end_at_eof").is_none()
        {
            shown["actual_end_at_eof"] = Value::from(end);
        }
        if let Some((next, offset)) = previous {
            if start < next || from < offset || (start == next) != (from == offset) {
                ordered = false;
            } else if start > next {
                gaps.push([next, start - 1]);
            }
        }
        previous = end.checked_add(1).map(|next| (next, until));
        ordered &= previous.is_some();
    }
    if ordered && !gaps.is_empty() && !printed.contains_key("interior_lines_not_selected") {
        printed.insert("interior_lines_not_selected".into(), json!(gaps));
    }
}

/// Preserve change order and zero-based diagnostic indexes. Only the outer
/// display is tabular; JS and canonical recovery still have named fields.
pub(super) fn change_columns(printed: &mut Map<String, Value>) {
    let Some(rows) = printed.get("changes").and_then(Value::as_array) else {
        return;
    };
    if !(2..=64).contains(&rows.len()) || printed.contains_key("change_columns") {
        return;
    }
    let Some(first) = rows[0].as_object().filter(|row| !row.is_empty()) else {
        return;
    };
    if !rows.iter().all(|row| {
        row.as_object().is_some_and(|fields| fields.keys().eq(first.keys()))
    }) {
        return;
    }
    // Values and row punctuation are unchanged. Replace N copies of the
    // quoted keys and their colons with one ordered list and its field name.
    let columns = json!(first.keys().collect::<Vec<_>>());
    let list_bytes = encoded_json_len(&columns);
    let key_bytes = list_bytes.saturating_sub(1);
    if key_bytes.saturating_mul(rows.len()) <= list_bytes.saturating_add(r#","change_columns":"#.len()) {
        return;
    }
    let Some(Value::Array(rows)) = printed.shift_remove("changes") else {
        return;
    };
    let table = rows.into_iter().map(|row| match row {
        Value::Object(fields) => Value::Array(fields.into_iter().map(|(_, value)| value).collect()),
        other => other,
    });
    printed.insert("change_columns".into(), columns);
    printed.insert("changes".into(), Value::Array(table.collect()));
}

/// Factor only the exact plan-store sentence. Never merge disposition,
/// evidence, or status fields, and never shorten an unresolved ID.
pub(super) fn delegation_inventory(projected: &mut Map<String, Value>) {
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

/// A complete merged display does not by itself identify its nonempty pipes.
/// Name them without implying any particular ordering of interleaved bytes.
pub(super) fn pipe_origin(raw: &Value, printed: &mut Map<String, Value>) {
    if raw["execution_state"] == "exited"
        && raw["exit_code"].is_number()
        && raw["process_exited"] == true
        && raw["session_id"].is_null()
        && raw["output_drained"] == true
        && raw["output_complete"] == true
        && raw["output_reduced"] == false
        && raw["streams_complete"] == true
        && raw["stream_chunks_complete"] == true
        && raw["output_decoding_notice"].is_null()
        && raw["stderr"].as_str().is_some_and(|s| !s.is_empty())
        && raw["output"].as_str().is_some_and(|s| !s.is_empty())
        && printed.get("output") == Some(&raw["output"])
        && !printed.contains_key("stderr")
        && !printed.contains_key("nonempty_pipes")
        && let Some(stdout) = raw["stdout"].as_str()
    {
        let pipes = if stdout.is_empty() { "stderr" } else { "stdout+stderr" };
        printed.insert("nonempty_pipes".into(), Value::from(pipes));
    }
}
