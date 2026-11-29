//! Request-local sharing. Only content still included in this projection may
//! own a reference; canonical history and native tool values are never edited.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;

use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::model_token_count;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;

const MIN_BODY_BYTES: usize = 256;
const MIN_EXEC_EXCERPT_BYTES: usize = 1024;
const MAX_EXEC_EXCERPT_OWNER_BYTES: usize = 32 * 1024;
const RECENT_EXEC_EXCERPT_OWNERS: usize = 8;

#[derive(Clone)]
struct IncludedBody {
    text: String,
    location: Value,
}

#[derive(Default)]
struct IncludedContent<'a> {
    user_inputs: HashMap<&'a str, Option<&'a [ContentItem]>>,
    exact: HashMap<[u8; 32], Vec<IncludedBody>>,
    literal_exec_outputs: VecDeque<(&'a str, Value)>,
    packed_evidence: HashMap<String, Value>,
    requirements: HashMap<String, Vec<IncludedBody>>,
    sources: HashMap<String, Vec<(usize, IncludedBody)>>,
    artifact_sources: HashMap<(String, String), String>,
    plan_calls: std::collections::HashSet<&'a str>,
    exec_calls: std::collections::HashSet<&'a str>,
    exec_wait_calls: std::collections::HashSet<&'a str>,
    plan_labels: HashMap<String, Value>,
}

#[derive(Clone)]
struct FrameSource {
    source: String,
    body: Option<u64>,
    selector: Value,
    range: Value,
}

pub(super) fn deduplicate(source: &Arc<[ResponseItem]>) -> Arc<[ResponseItem]> {
    let mut included = IncludedContent::default();
    let mut result = Arc::clone(source);
    for (item_index, item) in source.iter().enumerate() {
        let (call_id, output) = match item {
            ResponseItem::CustomToolCall { name, namespace, call_id, .. }
                if name == codex_code_mode_protocol::PUBLIC_TOOL_NAME
                    && namespace.as_deref().is_none_or(str::is_empty) =>
            {
                included.exec_calls.insert(call_id);
                continue;
            }
            ResponseItem::FunctionCall { name, namespace, call_id, .. }
                if name == codex_code_mode_protocol::WAIT_TOOL_NAME
                    && namespace.as_deref().is_none_or(str::is_empty) =>
            {
                included.exec_wait_calls.insert(call_id);
                continue;
            }
            ResponseItem::FunctionCall { name, namespace, call_id, .. }
                if name == "update_plan" && namespace.as_deref().is_none_or(str::is_empty) =>
            {
                included.plan_calls.insert(call_id);
                continue;
            }
            ResponseItem::Message { id: Some(id), role, content, .. }
                if role == "user" && id.starts_with("msg_user_") =>
            {
                included.user_inputs.entry(id.as_str())
                    .and_modify(|owner| *owner = None)
                    .or_insert(Some(content));
                continue;
            }
            ResponseItem::FunctionCallOutput {
                call_id, output, ..
            }
            | ResponseItem::CustomToolCallOutput {
                call_id, output, ..
            } => (call_id, output),
            _ => continue,
        };
        // Preserve text-item boundaries, images, encrypted content, success,
        // call identity and all other item metadata.
        let texts: Vec<_> = match &output.body {
            FunctionCallOutputBody::Text(text) => vec![(0, text)],
            FunctionCallOutputBody::ContentItems(items) => items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    if let FunctionCallOutputContentItem::InputText { text } = item {
                        Some((index, text))
                    } else {
                        None
                    }
                })
                .collect(),
        };
        let is_direct_plan = included.plan_calls.remove(call_id.as_str())
            && matches!(item, ResponseItem::FunctionCallOutput { .. })
            && output.success == Some(true)
            && matches!(&output.body, FunctionCallOutputBody::Text(_));
        let is_successful_exec = included.exec_calls.remove(call_id.as_str())
            && output.success == Some(true)
            && matches!(item, ResponseItem::CustomToolCallOutput { .. });
        let is_successful_exec_wait = included.exec_wait_calls.remove(call_id.as_str())
            && output.success == Some(true)
            && matches!(item, ResponseItem::FunctionCallOutput { .. });
        let is_exec_evidence = is_successful_exec
            && matches!(&output.body, FunctionCallOutputBody::Text(_));
        for (content_index, text) in texts {
            let location = json!({"call_id":call_id,"content_index":content_index});
            let Some(replacement) = is_exec_evidence
                .then(|| included.project_packed_evidence(text, &location))
                .flatten()
                .or_else(|| included.project_text(
                    text,
                    &location,
                    is_direct_plan,
                    is_exec_evidence,
                    is_successful_exec || is_successful_exec_wait,
                ))
            else {
                continue;
            };
            let output = match &mut Arc::make_mut(&mut result)[item_index] {
                ResponseItem::FunctionCallOutput { output, .. }
                | ResponseItem::CustomToolCallOutput { output, .. } => output,
                _ => unreachable!(),
            };
            match &mut output.body {
                FunctionCallOutputBody::Text(text) => *text = replacement,
                FunctionCallOutputBody::ContentItems(items) => {
                    if let FunctionCallOutputContentItem::InputText { text } =
                        &mut items[content_index]
                    {
                        *text = replacement;
                    }
                }
            }
        }
    }
    result
}

fn packed_evidence_display(text: &str) -> Option<(String, usize)> {
    // Only one losslessly parseable JSON array qualifies. Never recognize a
    // preformatted packet, substring, diagnostic, or incomplete output.
    if text.len() > 32 * 1024 || !text.starts_with('[') {
        return None;
    }
    let value = serde_json::from_str::<Value>(text).ok()?;
    if serde_json::to_string(&value).ok()? != text {
        return None;
    }
    let rows = value.as_array()?;
    let packet = codex_code_mode_protocol::pack_evidence_sequence(rows)?;
    let instruction = if packet.get("ranges").is_some() {
        "Packed JSON array: expand each inclusive [first,last] in order; do not fill gaps between ranges."
    } else {
        // The display also preserves the original field order. A table using
        // different orders would recover equal maps but not the original text.
        let first = rows.first()?.as_object()?;
        if !rows.iter().all(|row| row.as_object().is_some_and(|row| row.keys().eq(first.keys()))) {
            return None;
        }
        "Packed JSON array: each row maps its cells to columns by position; preserve row order and JSON value types."
    };
    let display = format!("{instruction}\n{packet}");
    if display.len() > 32 * 1024 {
        return None;
    }
    let tokens = model_token_count(&display);
    (tokens.saturating_add(8) <= model_token_count(text)).then_some((display, tokens))
}

impl<'a> IncludedContent<'a> {
    /// Reference only an earlier literal packed display, never its hidden raw bytes.
    fn project_packed_evidence(&mut self, text: &str, location: &Value) -> Option<String> {
        let (display, tokens) = packed_evidence_display(text)?;
        if let Some(owner) = self.packed_evidence.get(&display) {
            let repeated = json!({"already_in_context":reference(owner, &display)}).to_string();
            if model_token_count(&repeated).saturating_add(8) <= tokens {
                return Some(repeated);
            }
        } else {
            self.packed_evidence.insert(display.clone(), location.clone());
        }
        Some(display)
    }

    /// Share identical labels only with an earlier literal direct plan
    /// receipt in the current request. Statuses and authority remain current.
    fn project_plan_labels(&mut self, value: &mut Value, location: &Value) -> bool {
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
            "order": "same step_ids; copy only step text"
        });
        if reference.to_string().len() + 64 >= bytes {
            return false;
        }
        let Some(rows) = value.pointer_mut("/current_plan/plan").and_then(Value::as_array_mut) else {
            return false;
        };
        for row in rows {
            // Every row contained a string step field in the parsed literal.
            if let Some(row) = row.as_object_mut() {
                row.remove("step");
            }
        }
        value["current_plan"]["steps_from"] = reference;
        true
    }

    /// Share a complete nonsource payload without hiding its surrounding
    /// status, timing, recovery or other changed result metadata.
    fn project_body(&mut self, text: &str, location: &Value) -> Option<Value> {
        if text.len() < MIN_BODY_BYTES {
            return None;
        }
        let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
        if let Some(reference) = self.exact_body_reference(text, &digest) {
            return Some(reference);
        }
        self.exact.entry(digest).or_default().push(IncludedBody {
            text: text.to_string(),
            location: location.clone(),
        });
        None
    }

    fn exact_body_reference(&self, text: &str, digest: &[u8; 32]) -> Option<Value> {
        let owner = self.exact.get(digest)?.iter().find(|owner| owner.text == text)?;
        let reference = reference(&owner.location, text);
        (reference.to_string().len() + 64 < text.len()).then_some(reference)
    }

    fn source_key(&mut self, value: &Value) -> Option<String> {
        let key = source_key(value)?;
        let hash = value
            .get("canonical_sha256")
            .or_else(|| value.get("source_sha256"))?
            .as_str()?;
        if let Some(artifact) = value.get("artifact_id").and_then(Value::as_str) {
            let alias = (artifact.to_string(), hash.to_string());
            if value.get("path").is_some() || value.get("canonical_uri").is_some() {
                self.artifact_sources
                    .entry(alias)
                    .or_insert_with(|| key.clone());
            } else if let Some(source) = self.artifact_sources.get(&alias) {
                return Some(source.clone());
            }
        }
        Some(key)
    }

    // Code Mode can print a bare source selection with text(row.text), so there
    // is no source frame to match. Share only complete line excerpts whose
    // bytes are still literal in an earlier successful exec output.
    fn project_exec_excerpt(&mut self, text: &'a str, location: &Value) -> Option<String> {
        if !(MIN_EXEC_EXCERPT_BYTES..=MAX_EXEC_EXCERPT_OWNER_BYTES).contains(&text.len())
            || !text.contains('\n')
        {
            return None;
        }
        for (owner, origin) in self.literal_exec_outputs.iter().rev() {
            if owner.len() <= text.len() {
                continue;
            }
            for (start, _) in owner.match_indices(text) {
                let end = start + text.len();
                let line_start = start == 0 || owner.as_bytes()[start - 1] == b'\n';
                let line_end = end == owner.len()
                    || text.ends_with('\n')
                    || owner[end..].starts_with('\n')
                    || owner[end..].starts_with("\r\n");
                if line_start && line_end {
                    // A leading brace may be source code. Keep actual JSON
                    // values literal rather than treating them as excerpts.
                    if serde_json::from_str::<Value>(text).is_ok() {
                        break;
                    }
                    let mut excerpt = reference(origin, text);
                    excerpt["output_utf8_byte_range"] = json!({"start":start,"end_exclusive":end});
                    let display = json!({"already_in_context":excerpt}).to_string();
                    if model_token_count(&display).saturating_add(8) <= model_token_count(text) {
                        return Some(display);
                    }
                    break;
                }
            }
        }
        if self.literal_exec_outputs.len() == RECENT_EXEC_EXCERPT_OWNERS {
            self.literal_exec_outputs.pop_front();
        }
        self.literal_exec_outputs.push_back((text, location.clone()));
        None
    }

    fn project_text(
        &mut self,
        text: &'a str,
        location: &Value,
        is_plan: bool,
        is_exec_evidence: bool,
        is_code_mode_result: bool,
    ) -> Option<String> {
        if text.len() < MIN_BODY_BYTES {
            return None;
        }
        let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
        if let Some(owner) = self
            .exact
            .get(&digest)
            .into_iter()
            .flatten()
            .find(|owner| owner.text == text)
        {
            let reference =
                json!({"already_in_context":reference(&owner.location, text)}).to_string();
            if reference.len() < text.len() {
                return Some(reference);
            }
        }
        let mut result = String::new();
        let mut changed = false;
        let mut cursor = 0;
        let mut frames = Vec::new();
        while cursor < text.len() {
            let line_end = text[cursor..]
                .find('\n')
                .map_or(text.len(), |n| cursor + n + 1);
            let line = text[cursor..line_end].trim_end_matches(['\r', '\n']);
            if let Some(mut label) = source_label(line) {
                let bounds = label
                    .get("text_lines")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n > 0)
                    .and_then(|n| body_bounds(text, line_end, n));
                if let Some((end, next)) = bounds {
                    let body = &text[line_end..end];
                    let key = self.source_key(&label).or_else(|| {
                        let mut candidates = frames.iter().filter(|frame: &&FrameSource| {
                            if let Some(body) = frame.body {
                                label["body"].as_u64() == Some(body)
                            } else {
                                frame.selector == label["selector"]
                                    && frame.range == label["canonical_range"]
                            }
                        });
                        let first = candidates.next()?;
                        if first.body.is_some() {
                            return candidates.next().is_none().then(|| first.source.clone());
                        }
                        candidates
                            .all(|other| other.source == first.source)
                            .then(|| first.source.clone())
                    });
                    let projected = if label["complete"] != false {
                        if let Some(key) = key.as_deref() {
                            self.project_source(body, &label, key, location)
                        } else {
                            self.project_body(body, location)
                                .map(|reference| json!([{"already_in_context":reference}]))
                        }
                    } else {
                        None
                    };
                    if let Some(parts) = projected {
                        label["included_content"] = parts;
                        result.push_str("[source ");
                        result.push_str(&label.to_string());
                        result.push_str("]\n");
                        result.push_str(&text[end..next]);
                        changed = true;
                    } else {
                        result.push_str(&text[cursor..next]);
                    }
                    cursor = next;
                    continue;
                }
            } else if let Ok(mut value) = serde_json::from_str::<Value>(line) {
                frames.clear();
                let shaped =
                    self.project_json(&mut value, None, location, &mut frames, is_code_mode_result);
                let shared_plan = is_plan && cursor == 0 && line_end == text.len()
                    && self.project_plan_labels(&mut value, location);
                if shaped || shared_plan {
                    result.push_str(&value.to_string());
                    result.push_str(&text[cursor + line.len()..line_end]);
                    changed = true;
                    cursor = line_end;
                    continue;
                }
            }
            result.push_str(&text[cursor..line_end]);
            cursor = line_end;
        }
        // Never register the original bytes of a rewritten result: subsequent
        // references must not form chains to content that was removed above.
        if !changed {
            if is_exec_evidence && let Some(excerpt) = self.project_exec_excerpt(text, location) {
                return Some(excerpt);
            }
            self.exact.entry(digest).or_default().push(IncludedBody {
                text: text.to_string(),
                location: location.clone(),
            });
        }
        changed.then_some(result)
    }

    fn project_json(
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
                    let text = object["effective_capabilities"].to_string();
                    let mut origin = location.clone();
                    origin["field"] = json!("effective_capabilities");
                    if let Some(reference) = self.project_body(&text, &origin) {
                        object.insert("effective_capabilities".into(),
                            json!({"already_in_context":reference,"json_value":true}));
                        changed = true;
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
                    && object.get("status").is_none_or(|status| status == "ok")
                    && let Some(key) = key
                {
                    if let Some(text) = object.get("text").and_then(Value::as_str) {
                        let row = Value::Object(object.clone());
                        if let Some(parts) = self.project_source(text, &row, key, location) {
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
                        if let Some(text) = object.get(field).and_then(Value::as_str)
                            && let Some(reference) = self.project_body(text, location)
                        {
                            object
                                .insert(field.to_string(), json!({"already_in_context":reference}));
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
                        object.insert("retained_output".into(), json!({"already_in_context":reference}));
                        changed = true;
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
        }) || !object.get("no_progress").is_some_and(Value::is_boolean)
            || !object.get("effect").and_then(Value::as_str).is_some_and(|effect| {
                matches!(effect, "initial" | "structural_revision" | "status_only" | "no_op")
            })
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
        let mut changed = self.project_pinned_requirements(object);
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
                if repeated.to_string().len() + 64 < text.len() {
                    *value = repeated;
                    changed = true;
                }
            } else {
                let mut owner = location.clone();
                owner["requirement_id"] = Value::String(id.clone());
                owners.push(IncludedBody { text: text.to_string(), location: owner });
            }
        }
        changed
    }

    fn project_pinned_requirements(&self, object: &mut serde_json::Map<String, Value>) -> bool {
        let Some(pins) = object.get_mut("pinned_requirements").and_then(Value::as_object_mut)
        else {
            return false;
        };
        let mut changed = false;
        for pin in pins.values_mut() {
            let Some(text) = pin["text"].as_str().filter(|text| text.len() >= MIN_BODY_BYTES)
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
            if marker.to_string().len() + 64 < text.len() {
                pin["text"] = marker;
                changed = true;
            }
        }
        changed
    }

    fn project_source(
        &mut self,
        text: &str,
        row: &Value,
        key: &str,
        location: &Value,
    ) -> Option<Value> {
        let start = usize::try_from(row["canonical_range"]["start"].as_u64()?).ok()?;
        let end = usize::try_from(row["canonical_range"]["end"].as_u64()?).ok()?;
        if end.checked_sub(start)? != text.len() || text.len() < MIN_BODY_BYTES {
            return None;
        }
        let owners = self.sources.entry(key.to_string()).or_default();
        let mut overlaps = owners
            .iter()
            .filter_map(|(owner_start, owner)| {
                let left = start.max(*owner_start);
                let right = end.min(owner_start.checked_add(owner.text.len())?);
                if right.saturating_sub(left) < MIN_BODY_BYTES {
                    return None;
                }
                let wanted = text.get(left - start..right - start)?;
                let present = owner.text.get(left - owner_start..right - owner_start)?;
                // Identity alone never proves equality (malformed or changed
                // ranges fail open). Compare the overlapping bytes as well.
                (Sha256::digest(wanted.as_bytes()) == Sha256::digest(present.as_bytes())
                    && wanted == present)
                    .then_some((left, right, &owner.location))
            })
            .collect::<Vec<_>>();
        overlaps.sort_by_key(|(left, right, _)| (*left, std::cmp::Reverse(*right)));
        let mut parts = Vec::new();
        let mut unique = Vec::new();
        let mut cursor = start;
        for (left, right, owner) in overlaps {
            let left = left.max(cursor);
            if right <= left {
                continue;
            }
            if cursor < left {
                let part = &text[cursor - start..left - start];
                parts.push(json!({"canonical_range":{"start":cursor,"end":left},"text":part}));
                unique.push((cursor, part.to_string()));
            }
            parts.push(json!({"canonical_range":{"start":left,"end":right},
                "already_in_context":reference(owner, &text[left - start..right - start])}));
            cursor = right;
        }
        if cursor < end {
            let part = &text[cursor - start..];
            parts.push(json!({"canonical_range":{"start":cursor,"end":end},"text":part}));
            unique.push((cursor, part.to_string()));
        }
        // A compact reference must earn its overhead. Otherwise retain and
        // index the complete original, including any small overlaps.
        let replacement = Value::Array(parts);
        let saved = cursor > start && replacement.to_string().len() + 32 < text.len();
        if saved {
            for (offset, text) in unique {
                owners.push((
                    offset,
                    IncludedBody {
                        text,
                        location: location.clone(),
                    },
                ));
            }
            Some(replacement)
        } else {
            owners.push((
                start,
                IncludedBody {
                    text: text.to_string(),
                    location: location.clone(),
                },
            ));
            None
        }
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
            && last["fields"] == Value::Object(fields.clone())
        {
            last["paths"].as_array_mut().unwrap().push(path);
        } else {
            groups.push(json!({"fields":fields,"paths":[path]}));
        }
    }
    let encoded = json!({"encoding":"consecutive_shared_fields_v1","groups":groups});
    if encoded.to_string().len() + 32 >= object["unexplored"].to_string().len() {
        return false;
    }
    object.insert("unexplored".into(), encoded);
    true
}

fn source_key(value: &Value) -> Option<String> {
    let hash = value
        .get("canonical_sha256")
        .or_else(|| value.get("source_sha256"))?
        .as_str()?;
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let locator = value
        .get("canonical_uri")
        .or_else(|| value.get("path"))
        .or_else(|| value.get("artifact_id"))?
        .as_str()?;
    Some(
        json!([
            value.get("environment_id"),
            locator,
            hash,
            value.get("source_encoding"),
            value.get("selector_coordinate_space")
        ])
        .to_string(),
    )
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
    if alias.to_string().len() + 32 >= terminal.to_string().len() {
        return false;
    }
    object.insert("terminal".to_string(), alias);
    true
}

fn reference(location: &Value, text: &str) -> Value {
    let mut value = location.clone();
    value["sha256"] = Value::String(hex::encode(Sha256::digest(text.as_bytes())));
    value["bytes"] = json!(text.len());
    value
}

fn source_label(line: &str) -> Option<Value> {
    let value: Value =
        serde_json::from_str(line.strip_prefix("[source ")?.strip_suffix(']')?).ok()?;
    (value.is_object()
        && value.get("same_as_body").is_none()
        && value.get("already_in_context").is_none()
        && value.get("included_content").is_none())
    .then_some(value)
}

/// Counted frames, including their original trailing newline, are indivisible
/// unless the complete body is present. Truncated/legacy frames stay verbatim.
fn body_bounds(text: &str, start: usize, lines: usize) -> Option<(usize, usize)> {
    let mut search = start;
    for _ in 1..lines {
        search += text[search..].find('\n')? + 1;
    }
    Some(match text[search..].find('\n') {
        Some(offset) => (search + offset, search + offset + 1),
        None => (text.len(), text.len()),
    })
}
