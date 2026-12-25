//! Lossless display projection for structured receipts and packed evidence.

use std::borrow::Cow;
use std::collections::BTreeMap;

use codex_protocol::models::ContentItem;
use codex_utils_output_truncation::model_token_count;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;

use super::{
    FrameSource, IncludedBody, IncludedContent, MIN_BODY_BYTES, parse_lossless_json, reference,
    saves_tokens,
};

const PACKED_RANGES: &str = "Packed JSON array: expand each inclusive [first,last] in order; do not fill gaps between ranges.";
const PACKED_ROWS: &str = "Packed JSON array: each row maps its cells to columns by position; preserve row order and JSON value types.";
const PACKED_PATHS: &str = "Packed JSON path array: prefix each suffix with path_prefix in order.";
const PACKED_PATH_COLUMNS: &str = "Packed JSON tuple array: prepend the exact prefix to cells in the named zero-based columns. Other cells and row order are unchanged.";
const PLAN_LABEL_ORDER: &str = "same step_ids; copy only step text";

fn packed_evidence_display(text: &str) -> Option<(String, usize)> {
    // Only one losslessly parseable JSON array qualifies. Never recognize a
    // preformatted packet, substring, diagnostic, or incomplete output.
    if text.len() > 32 * 1024 || !text.starts_with('[') {
        return None;
    }
    let value = parse_lossless_json(text)?;
    let rows = value.as_array()?;
    let (packet, instruction) = if let Some(packet) =
        codex_code_mode_protocol::pack_evidence_sequence(rows)
    {
        let instruction = if packet.get("ranges").is_some() {
            PACKED_RANGES
        } else {
            // Different key orders would recover equal maps but not the original text.
            let first = rows.first()?.as_object()?;
            if !rows.iter().all(|row| row.as_object().is_some_and(|row| row.keys().eq(first.keys()))) {
                return None;
            }
            PACKED_ROWS
        };
        (packet, instruction)
    } else {
        pack_path_array(rows)?
    };
    let display = format!("{instruction}\n{packet}");
    if display.len() > 32 * 1024 {
        return None;
    }
    let tokens = model_token_count(&display);
    (tokens.saturating_add(8) <= model_token_count(text)).then_some((display, tokens))
}

/// Share an exact directory prefix in a literal path array or in columns of
/// a uniform tuple array. No platform normalization, sorting, or path probes.
fn pack_path_array(rows: &[Value]) -> Option<(Value, &'static str)> {
    if !(8..=512).contains(&rows.len()) {
        return None;
    }
    if let Some(paths) = rows.iter().map(Value::as_str).collect::<Option<Vec<_>>>()
        && let Some(prefix) = common_path_directory(paths.iter().copied())
    {
        let suffixes: Vec<_> = paths.iter().map(|path| &path[prefix.len()..]).collect();
        return Some((
            json!({"path_prefix": prefix, "suffixes": suffixes}),
            PACKED_PATHS,
        ));
    }
    let tuples = rows.iter().map(Value::as_array).collect::<Option<Vec<_>>>()?;
    let width = tuples.first()?.len();
    if !(1..=16).contains(&width) || tuples.iter().any(|tuple| tuple.len() != width) {
        return None;
    }
    let prefixes = (0..width)
        .filter_map(|column| {
            let paths = tuples.iter().map(|tuple| tuple[column].as_str()).collect::<Option<Vec<_>>>()?;
            common_path_directory(paths.into_iter()).map(|prefix| (column, prefix))
        })
        .collect::<BTreeMap<_, _>>();
    if prefixes.is_empty() {
        return None;
    }
    let mut compact = rows.to_vec();
    for row in &mut compact {
        let row = row.as_array_mut()?;
        for (column, prefix) in &prefixes {
            let path = row[*column].as_str()?;
            row[*column] = Value::from(path.strip_prefix(*prefix)?);
        }
    }
    Some((
        json!({"path_prefixes_by_column": prefixes, "rows": compact}),
        PACKED_PATH_COLUMNS,
    ))
}

fn common_path_directory<'a>(mut paths: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let first = paths.next()?;
    let bytes = first.as_bytes();
    let absolute = first.starts_with('/') || first.starts_with("\\\\")
        || (bytes.first().is_some_and(u8::is_ascii_alphabetic)
            && bytes.get(1) == Some(&b':')
            && bytes.get(2).is_some_and(|byte| matches!(byte, b'/' | b'\\')));
    if !absolute {
        return None;
    }
    let mut common = first.len();
    for path in paths {
        common = bytes[..common].iter().zip(path.as_bytes())
            .take_while(|(left, right)| left == right).count();
    }
    let end = bytes[..common].iter().rposition(|byte| matches!(byte, b'/' | b'\\'))? + 1;
    // The slash/backslash is ASCII, so this boundary is valid for every path.
    (end >= 8).then(|| &first[..end])
}

fn json_saves_tokens(original: &Value, replacement: &Value) -> bool {
    saves_tokens(&original.to_string(), &replacement.to_string())
}

impl<'a> IncludedContent<'a> {
    /// Reference only an earlier literal packed display, never its hidden raw bytes.
    pub(super) fn project_packed_evidence(&mut self, text: &str, location: &Value) -> Option<String> {
        let (display, tokens) = packed_evidence_display(text)?;
        if let Some(repeated) = self.repeated_display_reference(&display, location)
            && model_token_count(&repeated).saturating_add(8) <= tokens
        {
            return Some(repeated);
        }
        Some(display)
    }

    /// Share identical labels only with an earlier literal direct plan
    /// receipt in the current request. Statuses and authority remain current.
    pub(super) fn project_plan_labels(&mut self, value: &mut Value, location: &Value) -> bool {
        let parsed = (|| {
            let ids = value.get("step_ids")?.as_array()?;
            let rows = value.pointer("/current_plan/plan")?.as_array()?;
            if rows.is_empty() || ids.len() != rows.len() || rows.len() > 256 {
                return None;
            }
            let labels = rows.iter().map(|row| row.get("step")?.as_str()).collect::<Option<Vec<_>>>()?;
            let bytes = labels.iter().map(|label| label.len()).sum::<usize>();
            (bytes >= MIN_BODY_BYTES).then(|| (json!([ids, labels]).to_string(), bytes))
        })();
        let Some((key, bytes)) = parsed else {
            return false;
        };
        let Some(owner) = self.plan_labels.get(&key) else {
            self.plan_labels.insert(key, location.clone());
            return false;
        };
        let reference = json!({
            "call_id": owner["call_id"], "content_index": owner["content_index"],
            "order": PLAN_LABEL_ORDER
        });
        if reference.to_string().len() + 64 >= bytes {
            return false;
        }
        let original = value.to_string();
        let mut replacement = value.clone();
        let Some(rows) = replacement.pointer_mut("/current_plan/plan").and_then(Value::as_array_mut) else {
            return false;
        };
        for row in rows {
            // Every row contained a string step field in the parsed literal.
            if let Some(row) = row.as_object_mut() {
                row.remove("step");
            }
        }
        replacement["current_plan"]["steps_from"] = reference;
        if !saves_tokens(&original, &replacement.to_string()) {
            return false;
        }
        *value = replacement;
        true
    }

    fn project_capability(&mut self, value: &mut Value, origin: &mut Value, field: &str) -> bool {
        origin["field"] = json!(field);
        let text = value.to_string();
        let replacement = self.project_body(&text, origin, || Cow::Owned(text.clone()), |reference| {
            let marker = json!({"already_in_context":reference,"json_value":true});
            json_saves_tokens(value, &marker).then_some(marker)
        });
        if let Some(marker) = replacement {
            *value = marker;
            return true;
        }
        false
    }

    pub(super) fn project_json(
        &mut self,
        value: &mut Value,
        inherited: Option<&str>,
        location: &Value,
        frames: &mut Vec<FrameSource>,
        is_code_mode_result: bool,
    ) -> bool {
        let own_key = self.source_key(value);
        let key = own_key.as_deref().or(inherited);
        let mut changed = false;
        match value {
            Value::Object(object) => {
                // await_command's terminal receipt is also the last observation.
                // Keep a receipt at that index before projecting any of its fields.
                if is_code_mode_result {
                    changed |= compact_command_terminal_alias(object);
                }
                changed |= compact_listing_cutoffs(object);
                changed |= self.project_requirements(object, location);
                let spawn_capabilities = object.get("task_name").is_some_and(Value::is_string)
                    && object.get("assignment_id").is_some_and(Value::is_string)
                    && object.get("integration_plan").is_some_and(Value::is_string)
                    && object.get("overlap_warnings").is_some_and(Value::is_array)
                    && object.get("effective_capabilities").is_some_and(Value::is_object);
                if spawn_capabilities {
                    // Prefer the whole literal snapshot. Per-assignment revisions
                    // can differ even when the backend report is identical. Only
                    // history from before the report was dropped still carries one.
                    let snapshot = &mut object["effective_capabilities"];
                    let text = snapshot.to_string();
                    let mut origin = location.clone();
                    if let Some(reference) = self.exact_body_reference(&text, &Sha256::digest(text.as_bytes()).into()) {
                        let replacement = json!({"already_in_context":reference,"json_value":true});
                        if json_saves_tokens(snapshot, &replacement) {
                            *snapshot = replacement;
                            changed = true;
                        }
                    } else if let Some(report) = snapshot.get_mut("capabilities").filter(|v| v.is_object())
                        && self.project_capability(report, &mut origin, "effective_capabilities.capabilities")
                    {
                        // Never register the rewritten parent as a literal.
                        changed = true;
                    } else {
                        changed |= self.project_capability(snapshot, &mut origin, "effective_capabilities");
                    }
                }
                // Indexed read frames keep their coordinates in the body label,
                // not twice in the header. Bind only an unambiguous native source.
                if let Some(body) = object.get("body").and_then(Value::as_u64).filter(|n| *n > 0)
                    && !object.contains_key("text")
                    && !object.contains_key("canonical_range")
                    && let Some(key) = key
                {
                    frames.push(FrameSource {
                        source: key.to_string(),
                        body: Some(body),
                        selector: Value::Null,
                        range: Value::Null,
                    });
                }
                // Only exact acquired source rows qualify for range sharing.
                if object.contains_key("canonical_range")
                    && object.get("complete") != Some(&Value::Bool(false))
                    && object.get("status").is_none_or(|status| {
                        status == codex_protocol::artifact::ToolOutputSelectorStatus::Ok.as_str()
                    })
                    && let Some(key) = key
                {
                    if let Some(text) = object.get("text").and_then(Value::as_str) {
                        if let Some(parts) = self.project_source(
                            Cow::Owned(text.to_owned()),
                            &object["canonical_range"],
                            key,
                            location,
                            |parts| {
                                let original = json!({"text":text}).to_string();
                                let replacement = format!("{{\"included_content\":{parts}}}");
                                saves_tokens(&original, &replacement).then_some(parts)
                            },
                        ) {
                            object.remove("text");
                            object.insert("included_content".to_string(), parts);
                            changed = true;
                        }
                    } else if object.contains_key("text_lines") {
                        frames.push(FrameSource {
                            source: key.to_string(),
                            body: None,
                            selector: object.get("selector").cloned().unwrap_or(Value::Null),
                            range: object["canonical_range"].clone(),
                        });
                    }
                }
                if !object.contains_key("canonical_range") {
                    for field in ["output", "stdout", "stderr", "content", "text"] {
                        if let Some(original @ Value::String(text)) = object.get(field)
                            && let Some(replacement) = self.project_body(text, location, || Cow::Owned(text.clone()), |reference| {
                                let replacement = json!({"already_in_context":reference});
                                json_saves_tokens(original, &replacement).then_some(replacement)
                            })
                        {
                            object.insert(field.to_string(), replacement);
                            changed = true;
                        }
                    }
                    // An empty terminal drain can carry the full transcript again.
                    // Keep it literal unless this request still includes an exact copy.
                    if object.get("retained_output_complete") == Some(&Value::Bool(true))
                        && let Some(text) = object.get("retained_output").and_then(Value::as_str)
                            .filter(|text| text.len() >= MIN_BODY_BYTES)
                        && let Some(reference) =
                            self.exact_body_reference(text, &Sha256::digest(text.as_bytes()).into())
                    {
                        let replacement = json!({"already_in_context":reference});
                        if json_saves_tokens(&object["retained_output"], &replacement) {
                            object.insert("retained_output".into(), replacement);
                            changed = true;
                        }
                    }
                }
                for (name, child) in object.iter_mut() {
                    // A capability owner must remain literal; never reference an
                    // original whose nested fields this traversal rewrites later.
                    if name != "included_content" && !(spawn_capabilities && name == "effective_capabilities") {
                        changed |= self.project_json(child, key, location, frames, is_code_mode_result);
                    }
                }
            }
            Value::Array(array) => {
                for child in array {
                    changed |= self.project_json(child, key, location, frames, is_code_mode_result);
                }
            }
            _ => {}
        }
        changed
    }

    fn project_requirements(
        &mut self,
        object: &mut serde_json::Map<String, Value>,
        location: &Value,
    ) -> bool {
        // Restrict sharing to the successful producer receipt and its active
        // obligation IDs, never arbitrary text with a similarly named field.
        if !object.get("revision").and_then(Value::as_str).is_some_and(|revision| {
            revision.len() == 64 && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            return false;
        }
        let effect = object.get("effect").and_then(Value::as_str);
        let status_only = object.get("receipt").and_then(Value::as_str) == Some("status_v1");
        if status_only {
            if !matches!(effect, Some("status_only" | "no_op" | "already_satisfied"))
                || object.get("completion_authority").and_then(Value::as_str) != Some("checklist_only")
                || !object.get("changed").is_some_and(Value::is_array)
                || !object.get("unresolved").is_some_and(Value::is_array)
                || object.get("unresolved") != object.get("obligations").and_then(|v| v.get("unresolved"))
            {
                return false;
            }
        } else if !object.get("no_progress").is_some_and(Value::is_boolean)
            || !matches!(effect, Some("initial" | "structural_revision" | "status_only" | "no_op" | "already_satisfied"))
            || !object.get("step_ids").is_some_and(Value::is_array)
        {
            return false;
        }
        let Some(unresolved) = object.get("obligations")
            .and_then(|obligations| obligations.get("unresolved"))
            .and_then(Value::as_array).cloned()
        else {
            return false;
        };
        let mut changed = self.project_pinned_requirements(object, Some(&unresolved));
        if status_only {
            return changed;
        }
        changed |= self.project_pinned_requirements(object, None);
        let Some(requirements) = object.get_mut("remaining_requirements")
            .and_then(Value::as_object_mut)
        else {
            return changed;
        };
        for (id, value) in requirements {
            let Some(text) = value.as_str().filter(|text| text.len() >= MIN_BODY_BYTES) else {
                continue;
            };
            if !unresolved.iter().any(|identity| identity.as_str() == Some(id)) {
                continue;
            }
            let owners = self.requirements.entry(id.clone()).or_default();
            if let Some(owner) = owners.iter().find(|owner| owner.text == text) {
                let repeated = json!({"active":true,
                    "already_in_context":reference(&owner.location, text)});
                if json_saves_tokens(value, &repeated) {
                    *value = repeated;
                    changed = true;
                }
            } else {
                let mut owner = location.clone();
                owner["requirement_id"] = Value::String(id.clone());
                owners.push(IncludedBody { text: Cow::Owned(text.to_owned()), location: owner });
            }
        }
        changed
    }

    fn project_pinned_requirements(
        &self,
        object: &mut serde_json::Map<String, Value>,
        pending_ids: Option<&[Value]>,
    ) -> bool {
        let (section, field) = if pending_ids.is_some() {
            ("pending", "requirement")
        } else {
            ("pinned_requirements", "text")
        };
        let Some(pins) = object.get_mut(section).and_then(Value::as_object_mut)
        else {
            return false;
        };
        let mut changed = false;
        for (key, pin) in pins {
            if let Some(ids) = pending_ids
                && (pin["kind"] != "pin" || pin["owner"] != "agent" || pin["next_operation"] != "resolve"
                    || !ids.iter().any(|id| id.as_str() == Some(key)))
            {
                continue;
            }
            let Some(text) = pin[field].as_str().filter(|text| text.len() >= MIN_BODY_BYTES)
            else {
                continue;
            };
            let (Some(id), Some(hash)) =
                (pin["source"]["input_id"].as_str(), pin["source"]["sha256"].as_str())
            else {
                continue;
            };
            // Rebuild from this request only. A retired, mismatched or non-user
            // owner cannot replace live scope text in the projected receipt.
            let Some(Some(owner)) = self.user_inputs.get(id) else {
                continue;
            };
            let Some(index) = owner.iter().position(|part| {
                matches!(part, ContentItem::InputText { text: owned } if owned == text)
            }) else {
                continue;
            };
            if hex::encode(Sha256::digest(text.as_bytes())) != hash {
                continue;
            }
            // IDs may be stripped by the transport. Include an exact, bounded
            // beginning so the model can locate the earlier user text as well.
            let preview_end = text.char_indices().nth(48).map_or(text.len(), |(offset, _)| offset);
            // The enclosing pin still carries source.input_id and source.sha256.
            let marker = json!({"already_in_context":{
                "user_input":"this pin's source","content_index":index,
                "starts_with":&text[..preview_end],"bytes":text.len()
            }});
            if json_saves_tokens(&pin[field], &marker) {
                pin[field] = marker;
                changed = true;
            }
        }
        changed
    }
}

fn compact_listing_cutoffs(object: &mut serde_json::Map<String, Value>) -> bool {
    // Only native listing envelopes. This is a lossless model-only encoding:
    // raw history, native JS values and every cutoff/coverage field stay intact.
    if !["path", "environment_id", "effective_walk_options", "entries", "errors",
        "truncated", "complete"].iter().all(|field| object.contains_key(*field))
    {
        return false;
    }
    let Some(stops) = object.get("unexplored").and_then(Value::as_array) else {
        return false;
    };
    if stops.len() < 2 {
        return false;
    }
    let mut groups: Vec<Value> = Vec::new();
    for stop in stops {
        let Some(mut fields) = stop.as_object().cloned() else { return false };
        let Some(path @ Value::String(_)) = fields.remove("path") else { return false };
        if let Some(last) = groups.last_mut()
            && last["fields"].as_object() == Some(&fields)
            && let Some(paths) = last["paths"].as_array_mut()
        {
            paths.push(path);
        } else {
            groups.push(json!({"fields":fields,"paths":[path]}));
        }
    }
    let encoded = json!({"encoding":"consecutive_shared_fields_v1","groups":groups});
    if !json_saves_tokens(&object["unexplored"], &encoded) {
        return false;
    }
    object.insert("unexplored".into(), encoded);
    true
}

/// The alias is local to this JSON object; it cannot outlive its receipt
/// through transport deltas, history retirement or compaction.
fn compact_command_terminal_alias(object: &mut serde_json::Map<String, Value>) -> bool {
    let Some(terminal) = object.get("terminal").filter(|value| value.is_object()) else {
        return false;
    };
    let Some(observations) = object.get("observations").and_then(Value::as_array) else {
        return false;
    };
    // Require command receipt fields and complete equality, not just matching
    // text or exit codes. Distinct diagnostics, handles and stream slices win.
    if !terminal.get("output_drained").is_some_and(Value::is_boolean)
        || !terminal.get("exit_code").is_some_and(|value| value.is_number() || value.is_null())
        || observations.last() != Some(terminal)
    {
        return false;
    }
    let alias = json!({"same_as_observation_index":observations.len() - 1});
    if !json_saves_tokens(terminal, &alias) {
        return false;
    }
    object.insert("terminal".to_string(), alias);
    true
}
