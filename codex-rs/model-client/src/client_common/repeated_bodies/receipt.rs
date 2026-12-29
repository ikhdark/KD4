//! Lossless display projection for structured receipts and packed evidence.

use std::borrow::Cow;
use std::collections::BTreeMap;

use codex_utils_output_truncation::model_token_count;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;

use super::{
    FrameSource, IncludedContent, MIN_BODY_BYTES, parse_lossless_json, saves_tokens,
};

const PACKED_RANGES: &str = "Packed JSON array: expand each inclusive [first,last] in order; do not fill gaps between ranges.";
const PACKED_ROWS: &str = "Packed JSON array: each row maps its cells to columns by position; preserve row order and JSON value types.";
const PACKED_PATHS: &str = "Packed JSON path array: prefix each suffix with path_prefix in order.";
const PACKED_PATH_COLUMNS: &str = "Packed JSON tuple array: prepend the exact prefix to cells in the named zero-based columns. Other cells and row order are unchanged.";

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
                    if name != "included_content" {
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

}

fn compact_listing_cutoffs(object: &mut serde_json::Map<String, Value>) -> bool {
    // Only native listing envelopes. This is a lossless model-only encoding:
    // raw history, native JS values and every cutoff/coverage field stay intact.
    if !["path", "effective_walk_options", "entries", "errors",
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
